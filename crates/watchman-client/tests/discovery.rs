use std::path::PathBuf;

use watchman_client::Connector;

#[cfg(unix)]
#[tokio::test]
async fn explicit_unix_socket_does_not_require_cli_discovery() {
    let endpoint = PathBuf::from("/tmp/watchman-client-explicit.sock");

    let resolved = Connector::new()
        .unix_domain_socket(&endpoint)
        .resolve_unix_domain_path()
        .await
        .expect("an explicit endpoint should bypass CLI discovery");

    assert_eq!(resolved, endpoint);
}
