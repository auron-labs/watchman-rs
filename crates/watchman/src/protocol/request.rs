//! What command handlers read from a request: the session, the arguments, and
//! the options every command parses alike.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::errors::CommandError;
use crate::root::WatchedRoot;
use crate::subscription::SessionId;
use crate::wire_value::path_from_value;

pub(super) const MAX_SYNC_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

pub(super) struct Request<'a> {
    /// The command's name in the command table.
    pub(super) name: &'static str,
    pub(super) session: SessionId,
    pub(super) args: &'a [Value],
}

impl Request<'_> {
    /// The path argument most commands take second.
    pub(super) fn path(&self) -> Option<PathBuf> {
        self.args.get(1).and_then(path_from_value)
    }

    pub(super) fn root_path(&self) -> Result<PathBuf, CommandError> {
        let path = self
            .path()
            .ok_or("second argument must be a string expressing an absolute root path")?;
        if !path.is_absolute() {
            return Err("root path must be absolute".into());
        }
        Ok(path)
    }

    /// The string argument at `index`, which a command may name in `message`.
    pub(super) fn str_arg(&self, index: usize, message: &str) -> Result<&str, CommandError> {
        self.args
            .get(index)
            .and_then(Value::as_str)
            .ok_or_else(|| message.into())
    }
}

/// An integer `sync_timeout` bounded by [`MAX_SYNC_TIMEOUT_MS`], or `None`
/// when `value` is not an integer.
pub(super) fn bounded_sync_timeout(
    value: &Value,
    command: &str,
) -> Option<Result<u64, CommandError>> {
    if value.as_i64().is_some_and(|timeout| timeout < 0) {
        return Some(Err(format!(
            "the sync_timeout option passed to '{command}' must be a non-negative integer"
        )
        .into()));
    }
    let timeout = value.as_u64()?;
    Some(check_sync_timeout_bound(timeout, command))
}

pub(super) fn check_sync_timeout_bound(timeout: u64, command: &str) -> Result<u64, CommandError> {
    if timeout > MAX_SYNC_TIMEOUT_MS {
        return Err(format!(
            "the sync_timeout option passed to '{command}' must be <= {MAX_SYNC_TIMEOUT_MS}"
        )
        .into());
    }
    Ok(timeout)
}

/// A cookie synchronization a request waits for, resolved without waiting so
/// the daemon can perform the wait without holding its state lock.
pub(crate) struct PendingSync {
    pub(super) root: Arc<WatchedRoot>,
    pub(super) timeout: Duration,
}

impl PendingSync {
    pub(crate) fn wait(self) -> PreparedSync {
        let result = self.root.sync_to_now(self.timeout);
        PreparedSync {
            root: self.root,
            timeout: self.timeout,
            result,
        }
    }
}

/// The outcome of a [`PendingSync`], to be handed to the request it was
/// planned for.
#[derive(Debug)]
pub(crate) struct PreparedSync {
    pub(super) root: Arc<WatchedRoot>,
    pub(super) timeout: Duration,
    pub(super) result: io::Result<()>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::bounded_sync_timeout;

    #[test]
    fn sync_timeouts_above_the_bound_are_rejected_even_beyond_i64() {
        let error = bounded_sync_timeout(&json!(u64::MAX), "flush-subscriptions")
            .unwrap()
            .unwrap_err();

        assert!(error.to_string().contains("must be <="));
    }
}
