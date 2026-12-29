//! Sentry error reporting for the workspace's binaries, and the local path
//! redaction it shares with `watchman diag`.

use std::borrow::Cow;
use std::error::Error;
use std::sync::{Arc, LazyLock};

use regex::{Captures, Regex};
use sentry::protocol::Event;
use sentry::{ClientInitGuard, ClientOptions};

/// Reports panics and captured errors to the DSN this build was compiled with.
/// Returns `None` for a build without one, such as any build from source.
/// Dropping the guard sends the pending events, so it must drop before
/// `std::process::exit`.
pub fn init(name: &str, version: &str) -> Option<ClientInitGuard> {
    let dsn = option_env!("SENTRY_DSN")?.parse().ok()?;
    let mut options = client_options();
    options.dsn = Some(dsn);
    options.release = Some(format!("{name}@{version}").into());
    Some(sentry::init(options))
}

/// Reports an error that ends the process. Does nothing without [`init`].
pub fn capture(error: &dyn Error) {
    sentry::capture_error(error);
}

fn client_options() -> ClientOptions {
    let mut options = ClientOptions::default();
    options.before_send = Some(Arc::new(|event| Some(redact_event(event))));
    options
}

/// Removes the host name, and local paths from the text of an event.
fn redact_event(mut event: Event<'static>) -> Event<'static> {
    event.server_name = None;
    let exception_texts = event
        .exception
        .iter_mut()
        .filter_map(|exception| exception.value.as_mut());
    for text in event.message.iter_mut().chain(exception_texts) {
        *text = redact_paths(text).into_owned();
    }
    event
}

/// An absolute path: POSIX, UNC, or drive-letter. A path directly after a
/// quote runs to the matching closing quote; otherwise it ends at whitespace
/// or a delimiter.
#[expect(clippy::expect_used, reason = "the pattern is built from constants")]
static LOCAL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    let start = r"(?:[A-Za-z]:[/\\]|\\\\|/)";
    Regex::new(&format!(
        r#""{start}[^"]*|'{start}[^']*|{start}[^\s"',;)\]}}]*"#
    ))
    .expect("local path pattern is valid")
});

/// Replaces each absolute path in `text` with `<path>`.
pub fn redact_paths(text: &str) -> Cow<'_, str> {
    LOCAL_PATH.replace_all(text, |captures: &Captures<'_>| {
        match captures[0].chars().next() {
            Some(quote @ ('"' | '\'')) => format!("{quote}<path>"),
            _ => String::from("<path>"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_carry_neither_local_paths_nor_the_host_name() {
        let events = sentry::test::with_captured_events_options(
            || {
                capture(&std::io::Error::other(
                    "failed to lock pidfile /home/user/private/watchman.pid: process 7 owns it",
                ));
                sentry::capture_message(
                    r#"cannot open "C:\Users\user\my project""#,
                    sentry::Level::Error,
                );
            },
            client_options(),
        );

        let [error, message] = events.as_slice() else {
            panic!("expected two events, got {events:?}");
        };
        assert_eq!(
            error.exception[0].value.as_deref(),
            Some("failed to lock pidfile <path> process 7 owns it")
        );
        assert_eq!(message.message.as_deref(), Some(r#"cannot open "<path>""#));
        assert!(events.iter().all(|event| event.server_name.is_none()));
    }
}
