/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! An in-process `ProtocolState` served over a Unix socket, for driving the
//! typed client against the daemon's request handling without a process.

use std::io::Write as _;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use watchman::protocol::ProtocolState;

/// Handle to a server started by [`spawn_state_server`].
pub struct StateServer(thread::JoinHandle<()>);

impl StateServer {
    /// Waits for the server thread to finish once the client has disconnected,
    /// propagating a server-side panic. Drop the client first. The wait runs
    /// off the async runtime so the client's connection task can close the
    /// socket while this waits.
    pub async fn finished(self) {
        tokio::task::spawn_blocking(move || self.0.join().unwrap())
            .await
            .unwrap();
    }
}

/// Serves one client connection from an in-process `ProtocolState` over a
/// BSER v2 Unix socket until the client disconnects.
pub fn spawn_state_server(sock: &Path, state: ProtocolState) -> StateServer {
    spawn_shared_state_server(sock, Arc::new(Mutex::new(state)))
}

/// Like [`spawn_state_server`], for tests that also drive the state directly
/// (for example to inject watcher outcomes) while a client is connected.
pub fn spawn_shared_state_server(sock: &Path, state: Arc<Mutex<ProtocolState>>) -> StateServer {
    // Binding creates the socket file before the listen call, so binding in
    // the thread would let a client that sees the file get ECONNREFUSED.
    let listener = UnixListener::bind(sock).unwrap();
    let sockname = sock.to_str().unwrap().to_owned();
    StateServer(thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // A disconnect (or a malformed frame) ends the connection; the client
        // under test observes the failure.
        while let Ok(frame) = serde_bser::from_reader::<_, serde_bser::value::Value>(&mut stream) {
            // Decode the request the way the daemon does.
            let mut request = watchman::protocol_value::from_bser_value(frame);
            watchman::protocol_value::normalize_request_text(&mut request);
            let serde_json::Value::Array(request) = request else {
                panic!("request must be an array: {request}");
            };
            let envelopes = state.lock().unwrap().handle_request(&request, &sockname);
            for envelope in envelopes {
                let bytes = serde_bser::ser::serialize(Vec::new(), &envelope).unwrap();
                stream.write_all(&bytes).unwrap();
            }
        }
    }))
}

/// Connects a typed client to `sock` and resolves `root` through it.
pub async fn connect_and_resolve(
    sock: &Path,
    root: &Path,
) -> (watchman::Client, watchman::ResolvedRoot) {
    let client = watchman::Connector::new()
        .unix_domain_socket(sock)
        .connect()
        .await
        .unwrap();
    let resolved = client
        .resolve_root(watchman::CanonicalPath::canonicalize(root).unwrap())
        .await
        .unwrap();
    (client, resolved)
}
