//! One client connection: reading framed requests, running them against the
//! shared protocol state, and writing responses and unilateral output.

use std::io::{self, ErrorKind, Read, Write};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use serde_json::Value;

use crate::daemon_diagnostics::DaemonDiagnostics;
use crate::logging::{self, LogLevel};
use crate::protocol::{DEBUG_STATUS, PendingSync, ProtocolState, debug_status_envelope};
use crate::root::RootDiagnosticsSnapshot;
use crate::signals;
use crate::subscription::SessionHandle;
use crate::sync;

use crate::wire_codec::{self as codec, Encoding, NegotiatedEncoding};

/// How long a connection waits for a request before it checks for shutdown
/// and flushes unilateral output (subscription results) to the client.
pub(super) const IDLE_POLL: Duration = Duration::from_millis(50);

const SLOW_GLOBAL_LOCK_HOLD: Duration = Duration::from_millis(100);

/// A transport to one client.
///
/// A connection serves two jobs on one thread: requests and unilateral
/// output. So `read` must give up after the idle timeout (returning
/// `WouldBlock` or `TimedOut`) instead of blocking until a request arrives;
/// [`handle_client`] sets that timeout itself.
pub(super) trait ClientStream: Read + Write {
    fn set_idle_timeout(&mut self, timeout: Duration) -> io::Result<()>;
}

impl<T: ClientStream + ?Sized> ClientStream for &mut T {
    fn set_idle_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        (**self).set_idle_timeout(timeout)
    }
}

/// The daemon state every client connection shares.
#[derive(Clone)]
pub(super) struct SharedState {
    protocol: Arc<Mutex<ProtocolState>>,
    diagnostics: Arc<DaemonDiagnostics>,
    root_diagnostics: Arc<RootDiagnosticsSnapshot>,
}

impl SharedState {
    pub(super) fn new(state: ProtocolState) -> Self {
        Self {
            diagnostics: state.daemon_diagnostics(),
            root_diagnostics: state.root_diagnostics_snapshot(),
            protocol: Arc::new(Mutex::new(state)),
        }
    }

    pub(super) fn lock(&self) -> ProtocolStateGuard<'_> {
        self.track(sync::lock(&self.protocol))
    }

    pub(super) fn is_poisoned(&self) -> bool {
        self.protocol.is_poisoned()
    }

    /// `None` when another thread holds the daemon-wide lock.
    pub(super) fn try_lock(&self) -> Option<ProtocolStateGuard<'_>> {
        sync::try_lock(&self.protocol).map(|guard| self.track(guard))
    }

    fn track<'a>(&'a self, guard: MutexGuard<'a, ProtocolState>) -> ProtocolStateGuard<'a> {
        self.diagnostics.global_lock_acquired();
        ProtocolStateGuard {
            guard: Some(guard),
            diagnostics: &self.diagnostics,
            acquired_at: Instant::now(),
        }
    }
}

/// The daemon-wide protocol lock, reporting how long it was held.
pub(super) struct ProtocolStateGuard<'a> {
    guard: Option<MutexGuard<'a, ProtocolState>>,
    diagnostics: &'a DaemonDiagnostics,
    acquired_at: Instant,
}

impl ProtocolStateGuard<'_> {
    /// Lets watchers and triggers make progress, logging what failed.
    pub(super) fn run_runtime_activity(&mut self) {
        for error in self.poll_runtime_activity() {
            logging::write_log(LogLevel::Err, &error);
        }
    }
}

impl Deref for ProtocolStateGuard<'_> {
    type Target = ProtocolState;

    #[expect(clippy::expect_used, reason = "only `Drop` takes the guard")]
    fn deref(&self) -> &Self::Target {
        self.guard
            .as_deref()
            .expect("protocol state guard is present")
    }
}

impl DerefMut for ProtocolStateGuard<'_> {
    #[expect(clippy::expect_used, reason = "only `Drop` takes the guard")]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_deref_mut()
            .expect("protocol state guard is present")
    }
}

impl Drop for ProtocolStateGuard<'_> {
    fn drop(&mut self) {
        let held_for = self.acquired_at.elapsed();
        self.diagnostics.global_lock_released();
        drop(self.guard.take());
        if held_for >= SLOW_GLOBAL_LOCK_HOLD {
            logging::write_log(
                LogLevel::Err,
                &format!("slow global protocol-state lock hold: {held_for:?}"),
            );
        }
    }
}

struct SessionCleanup<'a> {
    shared: &'a SharedState,
    session: &'a SessionHandle,
}

impl Drop for SessionCleanup<'_> {
    fn drop(&mut self) {
        // A poisoned lock panics in `lock`, which aborts while already unwinding.
        if std::thread::panicking() && self.shared.is_poisoned() {
            return;
        }
        self.shared.lock().close_session(self.session);
    }
}

#[derive(Debug)]
enum ReadRequestResult {
    Request(Vec<u8>),
    Idle,
    Closed,
}

pub(super) fn handle_client(
    mut stream: impl ClientStream,
    shared: &SharedState,
) -> anyhow::Result<()> {
    stream.set_idle_timeout(IDLE_POLL)?;
    let session = SessionHandle::new();
    let _cleanup = SessionCleanup {
        shared,
        session: &session,
    };
    let _connection = shared.diagnostics.connection_opened();
    let mut session_encoding = NegotiatedEncoding::from(Encoding::Json);
    let mut pending = Vec::new();
    loop {
        if signals::should_stop() {
            break;
        }
        let buf = match read_request(&mut stream, &mut pending)? {
            ReadRequestResult::Request(buf) => buf,
            ReadRequestResult::Idle => {
                let within_limit = flush_session_output(
                    shared.try_lock(),
                    &session,
                    &mut stream,
                    session_encoding,
                )?;
                if !within_limit {
                    break;
                }
                continue;
            }
            ReadRequestResult::Closed => {
                logging::write_log(
                    LogLevel::Debug,
                    "client disconnected: peer closed the connection",
                );
                break;
            }
        };
        let (encoding, request) = match codec::decode_request(&buf) {
            Ok(decoded) => decoded,
            Err(rejected) => {
                logging::write_log(LogLevel::Err, "client disconnected: malformed request");
                if let Some(reply) = rejected.reply {
                    send(&mut stream, Encoding::Json.into(), reply)?;
                }
                break;
            }
        };
        session_encoding = encoding;
        if request.first().and_then(Value::as_str) == Some(DEBUG_STATUS) {
            let roots = shared.root_diagnostics.active_roots();
            let response =
                debug_status_envelope(&request, &roots, session.status(), &shared.diagnostics);
            send(&mut stream, encoding, response)?;
            let within_limit =
                flush_session_output(shared.try_lock(), &session, &mut stream, encoding)?;
            if !within_limit {
                break;
            }
            continue;
        }
        // Attaching a root walks its whole tree, and a cookie synchronization
        // can wait for a stalled watcher up to the request timeout. Both
        // happen without the daemon-wide lock, so unrelated clients still
        // make progress.
        loop {
            let attaching = shared.lock().plan_attach(&session, &request);
            let Some(root) = attaching else {
                break;
            };
            // The handler reports a failure, which the root remembers.
            let _ = root.prepare_for_use();
        }
        let planned = shared.lock().plan_sync(&request);
        let prepared = planned.map(PendingSync::wait);
        let responses = shared.lock().handle(&session, &request, prepared);
        for envelope in responses {
            send(&mut stream, encoding, envelope)?;
        }
        let within_limit =
            flush_session_output(Some(shared.lock()), &session, &mut stream, encoding)?;
        if !within_limit {
            break;
        }
    }
    Ok(())
}

fn send(
    stream: &mut impl Write,
    encoding: NegotiatedEncoding,
    envelope: Value,
) -> anyhow::Result<()> {
    stream.write_all(&codec::encode_envelope(encoding, envelope)?)?;
    Ok(())
}

/// Runs runtime activity and writes the session's pending unilateral output
/// to the client. `state` is `None` when the daemon-wide lock was busy, in
/// which case nothing is written. Returns `false` when the session exceeded
/// its output limit and must disconnect.
fn flush_session_output(
    state: Option<ProtocolStateGuard<'_>>,
    session: &SessionHandle,
    stream: &mut impl Write,
    encoding: NegotiatedEncoding,
) -> anyhow::Result<bool> {
    let Some(mut state) = state else {
        return Ok(true);
    };
    state.run_runtime_activity();
    let output = state.take_unilateral(session);
    drop(state);
    let Ok(envelopes) = output else {
        logging::write_log(
            LogLevel::Err,
            "client disconnected: session output limit reached",
        );
        return Ok(false);
    };
    for envelope in envelopes {
        send(stream, encoding, envelope)?;
    }
    Ok(true)
}

fn read_request(
    stream: &mut impl Read,
    pending: &mut Vec<u8>,
) -> anyhow::Result<ReadRequestResult> {
    loop {
        if let Some(request_len) = codec::split_frame(pending)? {
            let request = pending.drain(..request_len).collect();
            return Ok(ReadRequestResult::Request(request));
        }

        let mut chunk = [0; 4096];
        let read_len = serde_bser::frame::MAX_FRAME_BYTES
            .saturating_sub(pending.len())
            .min(chunk.len());
        if read_len == 0 {
            return Err(anyhow!(codec::REQUEST_TOO_LARGE));
        }
        match stream.read(&mut chunk[..read_len]) {
            Ok(0) if pending.is_empty() => return Ok(ReadRequestResult::Closed),
            Ok(0) => return Err(anyhow!("client disconnected mid-request")),
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if pending.is_empty() {
                    return Ok(ReadRequestResult::Idle);
                }
                return Err(anyhow!("timed out while reading request"));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Error};

    use serde_json::json;

    use super::*;

    impl ClientStream for Cursor<Vec<u8>> {
        fn set_idle_timeout(&mut self, _timeout: Duration) -> io::Result<()> {
            Ok(())
        }
    }

    struct TimeoutReader;

    impl Read for TimeoutReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(Error::new(ErrorKind::TimedOut, "timed out"))
        }
    }

    fn shared_state() -> SharedState {
        SharedState::new(ProtocolState::default())
    }

    #[test]
    fn session_cleanup_does_not_abort_when_unwinding_past_a_poisoned_lock() {
        let shared = shared_state();
        let session = SessionHandle::new();
        let _ = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = shared.protocol.lock().unwrap();
                    panic!("poison the protocol lock");
                })
                .join()
        });
        assert!(shared.is_poisoned());

        // A double panic here would abort the whole test process.
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _cleanup = SessionCleanup {
                shared: &shared,
                session: &session,
            };
            panic!("handler panic");
        }));
        assert!(unwound.is_err());
    }

    #[test]
    fn read_request_distinguishes_clean_disconnect_from_idle_timeout() {
        let mut pending = Vec::new();
        let closed = read_request(&mut Cursor::new(Vec::<u8>::new()), &mut pending).unwrap();
        assert!(matches!(closed, ReadRequestResult::Closed));

        let idle = read_request(&mut TimeoutReader, &mut pending).unwrap();
        assert!(matches!(idle, ReadRequestResult::Idle));
    }

    #[test]
    fn read_request_stops_when_a_partial_peer_makes_no_progress() {
        let mut pending = vec![0, 1];

        let error = read_request(&mut TimeoutReader, &mut pending).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("timed out while reading request")
        );
    }

    #[test]
    fn stalled_synchronization_does_not_block_an_independent_client() {
        let root_dir = test_support::tempdir();
        let root = root_dir.path().to_path_buf();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").expect("write root marker");

        let shared = shared_state();
        shared
            .lock()
            .handle_request(&[json!("watch-project"), json!(root)]);
        let watched = shared
            .lock()
            .roots()
            .resolve_exact(&root)
            .expect("resolve watched root")
            .expect("root should be watched")
            .root;
        // The watcher never observes the request cookie, so the sync below
        // runs until its deadline.
        watched.install_silent_backend_for_test();

        let stalled_shared = shared.clone();
        let stalled_root = root.clone();
        let stalled = std::thread::spawn(move || {
            let mut payload = serde_json::to_vec(&json!([
                "query",
                stalled_root,
                {"fields": ["name"], "sync_timeout": 1200}
            ]))
            .expect("encode stalled request");
            payload.push(b'\n');
            let mut stream = Cursor::new(payload);
            handle_client(&mut stream, &stalled_shared)
                .expect("stalled client request should finish");
            String::from_utf8(stream.into_inner()).expect("stalled response utf8")
        });

        // The stalled client's cookie file exists once it is waiting, so the
        // healthy request below overlaps the wait, not the client's startup.
        test_support::wait_until("the stalled client's cookie file", || {
            std::fs::read_dir(&root).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".watchman-cookie-")
                })
            })
        });

        let mut healthy = Cursor::new(b"[\"get-pid\"]\n".to_vec());
        handle_client(&mut healthy, &shared).expect("healthy client should be served");
        assert!(
            !stalled.is_finished(),
            "the healthy client only finished after the stalled synchronization timed out"
        );
        let response = String::from_utf8(healthy.into_inner()).expect("utf8 response");
        assert!(response.contains("\"pid\""), "healthy response: {response}");

        let stalled_response = stalled.join().expect("stalled client thread should finish");
        assert!(
            stalled_response.contains("timed out waiting for cookie"),
            "stalled synchronization must report its timeout: {stalled_response}"
        );
    }

    #[test]
    fn session_cleanup_forgets_the_sessions_subscriptions_on_drop() {
        let root_dir = test_support::tempdir();
        std::fs::write(root_dir.path().join(".watchmanconfig"), b"{}\n").unwrap();
        // Daemon registration canonicalizes roots, so compare against the
        // canonical fixture path on platforms where the temp dir is a symlink.
        let root = std::fs::canonicalize(root_dir.path()).unwrap();

        let shared = shared_state();
        let session = {
            let mut locked = shared.lock();
            let session = SessionHandle::new();
            let _ =
                locked.handle_request_for_session(&session, &[json!("watch-project"), json!(root)]);
            let _ = locked.handle_request_for_session(
                &session,
                &[
                    json!("subscribe"),
                    json!(root),
                    json!("daemon_sub"),
                    json!({"fields": ["name"]}),
                ],
            );
            assert_eq!(locked.subscriptions(&session).len(), 1);
            session
        };

        drop(SessionCleanup {
            shared: &shared,
            session: &session,
        });

        assert!(shared.lock().subscriptions(&session).is_empty());
    }

    #[test]
    fn a_disconnected_client_releases_the_states_it_asserted() {
        let root_dir = test_support::tempdir();
        let root = root_dir.path().to_path_buf();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        let shared = shared_state();
        let requests = [
            json!(["watch-project", root]),
            json!(["state-enter", root, {"name": "busy"}]),
            json!(["debug-get-asserted-states", root]),
        ]
        .map(|request| format!("{request}\n"))
        .concat();
        let mut client = Cursor::new(requests.clone().into_bytes());

        handle_client(&mut client, &shared).unwrap();

        let output = String::from_utf8(client.into_inner().split_off(requests.len())).unwrap();
        assert!(
            output.contains(r#""states":[{"name":"busy","state":"Asserted"}]"#),
            "the client should see its own state while connected: {output}"
        );
        let asserted = shared
            .lock()
            .handle_request(&[json!("debug-get-asserted-states"), json!(root)]);
        assert_eq!(asserted[0]["states"], json!([]));
    }

    /// Serves one request through `handle_client` and returns what the daemon
    /// wrote back.
    fn serve_one_request(request: &[u8]) -> Vec<u8> {
        let mut stream = Cursor::new(request.to_vec());
        handle_client(&mut stream, &shared_state()).unwrap();
        stream.into_inner().split_off(request.len())
    }

    #[test]
    fn malformed_bser_requests_close_without_response() {
        for request in [
            vec![0, 1, serde_bser::BSER_INT8, 1, 0xff],
            vec![0, 2, 0, 0, 0, 0, serde_bser::BSER_INT8, 1, 0xff],
        ] {
            let response = serve_one_request(&request);
            assert!(
                response.is_empty(),
                "malformed BSER v{} should produce no response, got {} bytes",
                request[1],
                response.len()
            );
        }
    }

    #[test]
    fn malformed_json_request_is_answered_with_an_error() {
        let response = serve_one_request(b"{\n");

        let response: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(response["version"], crate::PROTOCOL_VERSION);
        assert_eq!(
            response["error"],
            "invalid json at position 1: EOF while parsing an object"
        );
    }
}
