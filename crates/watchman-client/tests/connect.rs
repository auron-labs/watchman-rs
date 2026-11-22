#![cfg(test)]
#![cfg(unix)]

use std::os::unix::net::UnixListener as StdUnixListener;

use tempfile::TempDir;
use watchman_client::{Connector, Endpoint, connect_unix_socket};

#[tokio::test]
async fn connector_opens_an_explicit_unix_socket() {
    let dir = TempDir::with_prefix("wc-").expect("create test directory");
    let socket = dir.path().join("watchman.sock");
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind test Unix socket");

    let client = Connector::default()
        .endpoint(Endpoint::UnixSocket(socket))
        .connect()
        .await
        .expect("connect to explicit Unix socket");
    let (_stream, _) = listener.accept().await.expect("accept client connection");

    drop(client);
}

#[test]
fn connect_reaches_a_socket_path_longer_than_sun_path() {
    let dir = TempDir::with_prefix("wc-").expect("create test directory");
    let long_dir = dir.path().join("d".repeat(120));
    std::fs::create_dir(&long_dir).expect("create long directory");
    // A short alias lets the test bind a socket whose real path is too long.
    let alias = dir.path().join("s");
    std::os::unix::fs::symlink(&long_dir, &alias).expect("create alias");
    let listener = StdUnixListener::bind(alias.join("w.sock")).expect("bind test Unix socket");

    let long_path = long_dir.join("w.sock");
    assert!(long_path.as_os_str().len() > 120);
    let cwd = std::env::current_dir().expect("read working directory");

    let _stream = connect_unix_socket(&long_path).expect("connect by basename");
    listener.accept().expect("accept client connection");
    assert_eq!(
        std::env::current_dir().expect("read working directory"),
        cwd,
        "connect must restore the working directory"
    );
}
