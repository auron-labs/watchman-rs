#![cfg(test)]
use std::path::PathBuf;

use serde_json::json;
use watchman_client::fields::NameOnly;
use watchman_client::pdu::{QueryResult, SubscribeCommand, SubscribeRequest};

#[test]
fn subscription_command_and_unilateral_response_use_public_types() {
    let command = SubscribeCommand(
        "subscribe",
        PathBuf::from("/repo"),
        "client-test".to_string(),
        SubscribeRequest {
            fields: vec!["name"],
            ..Default::default()
        },
    );
    let mut encoded = Vec::new();
    serde_bser::ser::serialize(&mut encoded, &command).expect("serialize subscribe command");
    let value: serde_json::Value = serde_bser::from_slice(&encoded).expect("decode command");

    assert_eq!(value[0], json!("subscribe"));
    assert_eq!(value[1], json!("/repo"));
    assert_eq!(value[2], json!("client-test"));
    assert_eq!(value[3]["fields"], json!(["name"]));

    let mut encoded_response = Vec::new();
    serde_bser::ser::serialize(
        &mut encoded_response,
        json!({
            "version": "1.0",
            "clock": "c:1:1",
            "files": ["changed.rs"],
        }),
    )
    .expect("serialize unilateral response");
    let response: QueryResult<NameOnly> =
        serde_bser::from_slice(&encoded_response).expect("decode unilateral response");

    let mut files = response.files.expect("unilateral response has files");
    assert_eq!(
        files.remove(0).name.into_inner(),
        PathBuf::from("changed.rs")
    );
}

#[test]
fn empty_unilateral_response_without_files_is_valid() {
    let mut encoded = Vec::new();
    serde_bser::ser::serialize(
        &mut encoded,
        json!({
            "version": "1.0",
            "clock": "c:1:1",
            "subscription": "client-test",
            "unilateral": true,
            "is_fresh_instance": true,
        }),
    )
    .expect("serialize empty unilateral response");

    let response: QueryResult<NameOnly> =
        serde_bser::from_slice(&encoded).expect("decode empty unilateral response");
    assert!(response.files.is_none());
}
