/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#![cfg(windows)]

use std::io;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use watchman::Connector;
use watchman::named_pipe::NamedPipe;

mod common;

struct Server {
    child: Child,
}

impl Server {
    fn start(pipe: &std::path::Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .arg("--foreground")
            .arg("--named-pipe-path")
            .arg(pipe)
            .arg("--no-save-state")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("foreground named-pipe daemon should start");
        Self { child }
    }

    fn wait_for_exit(&mut self) {
        use process_control::{ChildExt, Control};

        let status = self
            .child
            .controlled()
            .time_limit(Duration::from_secs(10))
            .wait()
            .expect("server status should be readable")
            .expect("server did not exit after shutdown-server");
        assert!(status.success(), "server exited unsuccessfully: {status}");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

async fn connect(pipe: &std::path::Path) -> NamedPipe {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match watchman_client::connect_endpoint(&watchman_client::Endpoint::from_path(pipe)).await {
            Ok(stream) => return stream,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => panic!("could not connect to named pipe {}: {err}", pipe.display()),
        }
    }
}

async fn request_json(pipe: &std::path::Path, request: serde_json::Value) -> serde_json::Value {
    let mut stream = connect(pipe).await;
    let mut request = serde_json::to_vec(&request).expect("request should serialize");
    request.push(b'\n');
    stream
        .write_all(&request)
        .await
        .expect("request should be written");
    read_json_line(&mut stream).await
}

async fn read_json_line(stream: &mut NamedPipe) -> serde_json::Value {
    let mut line = Vec::new();
    BufReader::new(stream)
        .read_until(b'\n', &mut line)
        .await
        .expect("response should be readable");
    assert!(
        line.ends_with(b"\n"),
        "server closed pipe before responding"
    );
    serde_json::from_slice(&line).expect("response should be JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreground_named_pipe_handles_framing_concurrent_clients_and_shutdown() {
    let pipe = common::named_pipe_path("integration");
    let mut server = Server::start(&pipe);

    let client = Connector::new()
        .named_pipe_path(&pipe)
        .connect()
        .await
        .expect("client connector should use the named-pipe transport");
    let client_version = client
        .version()
        .await
        .expect("client should receive a version response over the named pipe");
    assert_eq!(client_version.version, watchman::PROTOCOL_VERSION);
    drop(client);

    let version = request_json(&pipe, serde_json::json!(["version"])).await;
    assert_eq!(version["version"], watchman::PROTOCOL_VERSION);

    let sockname = request_json(&pipe, serde_json::json!(["get-sockname"])).await;
    assert_eq!(sockname["sockname"], pipe.display().to_string());
    assert!(sockname.get("unix_domain").is_none());

    let mut malformed = connect(&pipe).await;
    malformed
        .write_all(b"{not-json}\n")
        .await
        .expect("malformed request should be written");
    let error = read_json_line(&mut malformed).await;
    assert!(
        error["error"]
            .as_str()
            .is_some_and(|message| message.contains("invalid json")),
        "unexpected malformed-request response: {error}"
    );

    let clients = (0..4).map(|_| {
        let pipe = pipe.clone();
        tokio::spawn(async move { request_json(&pipe, serde_json::json!(["get-pid"])).await })
    });
    for client in clients {
        let response = client.await.expect("client task should not panic");
        assert_eq!(response["pid"], server.child.id());
    }

    let bser_client = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg("--named-pipe-path")
        .arg(&pipe)
        .arg("--no-spawn")
        .arg("--server-encoding")
        .arg("bser-v2")
        .arg("version")
        .output()
        .expect("BSER client command should run");
    assert!(
        bser_client.status.success(),
        "BSER client failed: {}",
        String::from_utf8_lossy(&bser_client.stderr)
    );
    let bser_response: serde_json::Value = serde_json::from_slice(&bser_client.stdout)
        .expect("BSER response should be rendered as JSON");
    assert_eq!(bser_response["version"], watchman::PROTOCOL_VERSION);

    let shutdown = request_json(&pipe, serde_json::json!(["shutdown-server"])).await;
    assert_eq!(shutdown["shutdown-server"], true);
    server.wait_for_exit();

    let Err(io_err) =
        watchman_client::connect_endpoint(&watchman_client::Endpoint::from_path(&pipe)).await
    else {
        panic!("named pipe should close after shutdown");
    };
    assert!(
        matches!(
            io_err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ),
        "unexpected error after shutdown: {io_err}"
    );
}
