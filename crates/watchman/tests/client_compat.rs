fn old_connector_is_new(connector: watchman::Connector) -> watchman_client::Connector {
    connector
}

fn new_client_is_old(client: watchman_client::Client) -> watchman::Client {
    client
}

fn old_connection_lost_is_new(error: watchman::ConnectionLost) -> watchman_client::ConnectionLost {
    error
}

fn new_error_is_old(error: watchman_client::Error) -> watchman::Error {
    error
}

fn old_root_is_new(root: watchman::ResolvedRoot) -> watchman_client::ResolvedRoot {
    root
}

fn new_endpoint_is_old(endpoint: watchman_client::Endpoint) -> watchman::Endpoint {
    endpoint
}

fn new_path_is_old(path: watchman_client::CanonicalPath) -> watchman::CanonicalPath {
    path
}

fn old_subscription_is_new(
    subscription: watchman::Subscription<watchman::fields::NameOnly>,
) -> watchman_client::Subscription<watchman_client::fields::NameOnly> {
    subscription
}

fn new_subscription_data_is_old(
    data: watchman_client::SubscriptionData<watchman_client::fields::NameOnly>,
) -> watchman::SubscriptionData<watchman::fields::NameOnly> {
    data
}

fn old_value_is_new(value: watchman::Value) -> watchman_client::Value {
    value
}

fn new_expr_is_old(expression: watchman_client::expr::Expr) -> watchman::expr::Expr {
    expression
}

fn old_field_is_new(field: watchman::fields::NameField) -> watchman_client::fields::NameField {
    field
}

fn new_pdu_is_old(timeout: watchman_client::pdu::SyncTimeout) -> watchman::pdu::SyncTimeout {
    timeout
}

#[cfg(windows)]
fn old_named_pipe_is_new(
    pipe: watchman::named_pipe::NamedPipe,
) -> watchman_client::named_pipe::NamedPipe {
    pipe
}

#[cfg(windows)]
fn new_named_pipe_is_old(
    pipe: watchman_client::named_pipe::NamedPipe,
) -> watchman::named_pipe::NamedPipe {
    pipe
}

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

mod new_import_path {
    use serde::Deserialize;
    use watchman_client::prelude::*;

    query_result_type! {
        pub struct ResultType {
            name: NameField,
            exists: ExistsField,
        }
    }
}

#[test]
fn compatibility_exports_preserve_client_type_identity() {
    let _ = old_connector_is_new as fn(watchman::Connector) -> watchman_client::Connector;
    let _ = new_client_is_old as fn(watchman_client::Client) -> watchman::Client;
    let _ = old_connection_lost_is_new
        as fn(watchman::ConnectionLost) -> watchman_client::ConnectionLost;
    let _ = new_error_is_old as fn(watchman_client::Error) -> watchman::Error;
    let _ = old_root_is_new as fn(watchman::ResolvedRoot) -> watchman_client::ResolvedRoot;
    let _ = new_endpoint_is_old as fn(watchman_client::Endpoint) -> watchman::Endpoint;
    let _ = new_path_is_old as fn(watchman_client::CanonicalPath) -> watchman::CanonicalPath;
    let _ = old_subscription_is_new
        as fn(
            watchman::Subscription<watchman::fields::NameOnly>,
        ) -> watchman_client::Subscription<watchman_client::fields::NameOnly>;
    let _ = new_subscription_data_is_old
        as fn(
            watchman_client::SubscriptionData<watchman_client::fields::NameOnly>,
        ) -> watchman::SubscriptionData<watchman::fields::NameOnly>;
    let _ = old_value_is_new as fn(watchman::Value) -> watchman_client::Value;
    let _ = new_expr_is_old as fn(watchman_client::expr::Expr) -> watchman::expr::Expr;
    let _ =
        old_field_is_new as fn(watchman::fields::NameField) -> watchman_client::fields::NameField;
    let _ = new_pdu_is_old as fn(watchman_client::pdu::SyncTimeout) -> watchman::pdu::SyncTimeout;
    #[cfg(windows)]
    {
        let _ = old_named_pipe_is_new
            as fn(watchman::named_pipe::NamedPipe) -> watchman_client::named_pipe::NamedPipe;
        let _ = new_named_pipe_is_old
            as fn(watchman_client::named_pipe::NamedPipe) -> watchman::named_pipe::NamedPipe;
    }

    assert_eq!(
        <old_import_path::ResultType as watchman::fields::QueryFieldList>::field_list(),
        ["name", "exists"]
    );
    assert_eq!(
        <new_import_path::ResultType as watchman_client::fields::QueryFieldList>::field_list(),
        ["name", "exists"]
    );
}
