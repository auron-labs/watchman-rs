use serde::Deserialize;
#[cfg(any(unix, windows))]
use std::path::PathBuf;
use watchman_client::expr::Expr;
use watchman_client::fields::{NameField, QueryFieldList};
use watchman_client::pdu::{QueryRequestCommon, SubscribeRequest};
use watchman_client::prelude::*;

query_result_type! {
    struct DirectPreludeResult {
        name: NameField,
        exists: ExistsField,
    }
}

#[test]
fn modules_prelude_and_macro_are_public() {
    let _connector = Connector::new();
    #[cfg(unix)]
    let _endpoint = Endpoint::UnixSocket(PathBuf::from("/tmp/watchman.sock"));
    let _expression = Expr::True;
    let _query = QueryRequestCommon::default();
    let _subscription = SubscribeRequest::default();

    assert_eq!(DirectPreludeResult::field_list(), ["name", "exists"]);
}

#[cfg(windows)]
#[test]
fn windows_named_pipe_client_api_remains_publicly_compatible() {
    let pipe = PathBuf::from(r"\\.\pipe\watchman-client-public-api-test");
    let _endpoint = Endpoint::NamedPipe(pipe.clone());
    let _connector = Connector::new().named_pipe_path(&pipe);
    let _: Option<watchman_client::named_pipe::NamedPipe> = None;
}

#[cfg(unix)]
#[tokio::test]
#[allow(deprecated)]
async fn deprecated_unix_resolver_remains_publicly_compatible() {
    let socket = PathBuf::from("/tmp/watchman-client-compat.sock");
    let resolved = Connector::new()
        .unix_domain_socket(&socket)
        .resolve_unix_domain_path()
        .await
        .expect("an explicit Unix socket should not require discovery");

    assert_eq!(resolved, socket);
}
