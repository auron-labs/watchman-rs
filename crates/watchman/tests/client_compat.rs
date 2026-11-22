#![cfg(test)]
// The `watchman` crate re-exports the client API from `watchman-client`. Each
// assignment below compiles only while both paths name the identical type.
const _: fn(watchman::Connector) -> watchman_client::Connector = |value| value;
const _: fn(watchman_client::Client) -> watchman::Client = |value| value;
const _: fn(watchman::ConnectionLost) -> watchman_client::ConnectionLost = |value| value;
const _: fn(watchman_client::Error) -> watchman::Error = |value| value;
const _: fn(watchman::ResolvedRoot) -> watchman_client::ResolvedRoot = |value| value;
const _: fn(watchman_client::Endpoint) -> watchman::Endpoint = |value| value;
const _: fn(watchman_client::CanonicalPath) -> watchman::CanonicalPath = |value| value;
const _: fn(
    watchman::Subscription<watchman::fields::NameOnly>,
) -> watchman_client::Subscription<watchman_client::fields::NameOnly> = |value| value;
const _: fn(
    watchman_client::SubscriptionData<watchman_client::fields::NameOnly>,
) -> watchman::SubscriptionData<watchman::fields::NameOnly> = |value| value;
const _: fn(watchman::Value) -> watchman_client::Value = |value| value;
const _: fn(watchman_client::expr::Expr) -> watchman::expr::Expr = |value| value;
const _: fn(watchman::fields::NameField) -> watchman_client::fields::NameField = |value| value;
const _: fn(watchman_client::pdu::SyncTimeout) -> watchman::pdu::SyncTimeout = |value| value;
#[cfg(windows)]
const _: fn(watchman::named_pipe::NamedPipe) -> watchman_client::named_pipe::NamedPipe =
    |value| value;
#[cfg(windows)]
const _: fn(watchman_client::named_pipe::NamedPipe) -> watchman::named_pipe::NamedPipe =
    |value| value;

mod old_import_path {
    use serde::Deserialize;
    use watchman::prelude::*;

    query_result_type! {
        pub struct ResultType {
            name: NameField,
            exists: ExistsField,
        }
    }
}

#[test]
fn watchman_prelude_expands_query_result_type() {
    assert_eq!(
        <old_import_path::ResultType as watchman::fields::QueryFieldList>::field_list(),
        ["name", "exists"]
    );
}
