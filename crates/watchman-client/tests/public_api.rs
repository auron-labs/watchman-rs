use serde::Deserialize;
#[cfg(unix)]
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
