#![cfg(test)]
use std::path::PathBuf;
use watchman_client::Error;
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
    let _ = Endpoint::UnixSocket(PathBuf::from("/tmp/watchman.sock"));
    let _ = Expr::True;
    let _query = QueryRequestCommon::default();
    let _subscription = SubscribeRequest::default();

    assert_eq!(DirectPreludeResult::field_list(), ["name", "exists"]);
}

/// The macro must expand in a module that imports nothing.
mod unimported {
    watchman_client::query_result_type! {
        pub struct Fields {
            name: watchman_client::fields::NameField,
            size: watchman_client::fields::SizeField,
        }
    }

    #[test]
    fn query_result_type_needs_no_imports() {
        assert_eq!(
            <Fields as watchman_client::fields::QueryFieldList>::field_list(),
            ["name", "size"]
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_named_pipe_client_api_remains_publicly_compatible() {
    let pipe = PathBuf::from(r"\\.\pipe\watchman-client-public-api-test");
    let _endpoint = Endpoint::NamedPipe(pipe.clone());
    let _connector = Connector::new().named_pipe_path(&pipe);
    let _: Option<watchman_client::named_pipe::NamedPipe> = None;
}

#[test]
fn public_errors_do_not_render_protocol_or_endpoint_payloads() {
    let errors = [
        Error::MissingField {
            fieldname: "sockname",
            command: "get-sockname --raw-command".to_string(),
            response: "raw protocol response".to_string(),
        },
        Error::Deserialize {
            data: b"raw protocol bytes".to_vec(),
            source: std::io::Error::other("raw parser source").into(),
        },
        Error::Connect {
            endpoint: PathBuf::from("/tmp/raw-environment-endpoint"),
            source: Box::new(std::io::Error::other("raw connection source")),
        },
    ];

    for error in errors {
        let display = error.to_string();
        let debug = format!("{error:?}");
        for secret in [
            "raw-command",
            "raw protocol response",
            "raw protocol bytes",
            "raw parser source",
            "raw-environment-endpoint",
            "raw connection source",
        ] {
            assert!(
                !display.contains(secret),
                "display leaked {secret}: {display}"
            );
            assert!(!debug.contains(secret), "debug leaked {secret}: {debug}");
        }
    }
}
