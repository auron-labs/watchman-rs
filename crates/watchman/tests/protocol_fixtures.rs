/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::Deserialize;
use serde_json::json;
use watchman::fields::NameOnly;
use watchman::pdu::QueryResult;
use watchman::pdu::SubscribeResponse;
use watchman::protocol::ProtocolState;
use watchman::session::ClientSession;
use watchman::test_support::{
    decode_bser, decode_bser_value, decode_hex_fixture, split_bser_frames,
};

#[derive(Deserialize)]
struct Manifest {
    scenarios: Vec<ManifestScenario>,
}

#[derive(Deserialize)]
struct ManifestScenario {
    id: String,
    fixture_file: String,
    response_encoding: Option<String>,
    typed_decode: Option<String>,
}

#[derive(Deserialize)]
struct FixtureEnvelope {
    normalized_response: HashMap<String, serde_json::Value>,
    response_hex: Option<String>,
}

fn load_manifest() -> Manifest {
    let manifest_json = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/protocol/manifest.json"),
    )
    .expect("manifest");
    serde_json::from_str(&manifest_json).expect("valid manifest")
}

fn fixture_for(scenario: &ManifestScenario) -> FixtureEnvelope {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/protocol")
        .join(&scenario.fixture_file);
    let fixture_json = fs::read_to_string(path).expect("read fixture");
    serde_json::from_str(&fixture_json).expect("valid fixture JSON")
}

fn scenario_by_id<'a>(manifest: &'a Manifest, id: &str) -> &'a ManifestScenario {
    manifest
        .scenarios
        .iter()
        .find(|item| item.id == id)
        .unwrap_or_else(|| panic!("missing fixture scenario {id}"))
}

fn normalize_response(
    value: serde_json::Value,
    sockname: &str,
    root: &std::path::Path,
) -> HashMap<String, serde_json::Value> {
    let mut value = value;
    let object = value.as_object_mut().expect("response should be an object");
    for key in ["version", "clock"] {
        if object.contains_key(key) {
            object.insert(key.to_string(), json!(format!("<{key}>")));
        }
    }
    for key in ["sockname", "unix_domain"] {
        if object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| value == sockname)
        {
            object.insert(key.to_string(), json!("<sockname>"));
        }
    }
    for key in ["root", "watch"] {
        if object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| value == root.to_string_lossy())
        {
            object.insert(key.to_string(), json!("<root>"));
        }
    }
    serde_json::from_value(value).expect("normalized response should remain an object")
}

#[test]
fn replays_bser_transport_fixtures() {
    let manifest = load_manifest();
    for id in ["bser-v1-get-sockname", "bser-v2-get-sockname"] {
        let scenario = scenario_by_id(&manifest, id);
        assert!(
            matches!(
                scenario.response_encoding.as_deref(),
                Some("bser-v1" | "bser-v2")
            ),
            "unexpected response encoding for {id}"
        );
        let fixture = fixture_for(scenario);
        let raw_bytes = decode_hex_fixture(fixture.response_hex.as_ref().expect("response_hex"));

        let frames = split_bser_frames(&raw_bytes).expect("split response frames");
        assert_eq!(frames.len(), 1, "{id} should decode to exactly one frame");
        let decoded = decode_bser_value(frames[0].as_ref()).expect("decode response frame");
        let json_value = serde_json::to_value(decoded).expect("convert decoded value");
        let object = json_value.as_object().expect("decoded bser object");
        assert!(object.contains_key("sockname"), "{id}");
        assert!(!object.contains_key("unix_domain"), "{id}");
        assert!(object.contains_key("version"), "{id}");
    }
}

#[test]
fn replays_subscribe_initial_response_fixture() {
    let manifest = load_manifest();
    let scenario = manifest
        .scenarios
        .into_iter()
        .find(|item| item.id == "subscribe-initial-response")
        .expect("subscribe-initial-response scenario");

    assert_eq!(scenario.typed_decode.as_deref(), Some("SubscribeResponse"));
    let fixture = fixture_for(&scenario);
    let response = serde_bser::ser::serialize(Vec::new(), fixture.normalized_response)
        .expect("serialize fixture");
    let _: SubscribeResponse = decode_bser(&response).expect("typed subscribe decode");
}

#[test]
fn unilateral_fixture_decodes_as_typed_query_result() {
    let manifest = load_manifest();
    let scenario = manifest
        .scenarios
        .into_iter()
        .find(|item| item.id == "subscribe-unilateral-envelope")
        .expect("subscribe-unilateral-envelope scenario");

    let fixture = fixture_for(&scenario);
    let response = serde_bser::ser::serialize(Vec::new(), fixture.normalized_response)
        .expect("serialize fixture");
    let _: QueryResult<NameOnly> = decode_bser(&response).expect("typed unilateral decode");
}

#[test]
fn rejects_malformed_bser_fixture() {
    let malformed = vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let result = split_bser_frames(&malformed);
    assert!(result.is_err());
}

#[cfg(unix)]
#[test]
fn get_sockname_fixtures_match_live_protocol_state_envelope() {
    let manifest = load_manifest();
    let mut state = ProtocolState::default();
    let actual = state
        .handle_request(&[json!("get-sockname")], "/tmp/sock")
        .into_iter()
        .next()
        .expect("get-sockname response");
    let normalized = normalize_response(actual, "/tmp/sock", Path::new("/unused-root"));

    for scenario_id in [
        "json-compact-get-sockname",
        "json-pretty-get-sockname",
        "bser-v1-get-sockname",
        "bser-v2-get-sockname",
    ] {
        let fixture = fixture_for(scenario_by_id(&manifest, scenario_id));
        assert_eq!(normalized, fixture.normalized_response, "{scenario_id}");
    }
}

#[test]
fn subscribe_fixtures_match_live_protocol_state_envelopes() {
    let manifest = load_manifest();
    let dir = tempfile::TempDir::with_prefix("wm-").unwrap();
    // The daemon canonicalizes watched roots, so fixtures compare against the
    // canonical path on platforms where the temp dir is a symlink.
    let root = fs::canonicalize(dir.path()).unwrap();
    let sockname = "/tmp/protocol-fixtures.sock";
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();

    let _ = state
        .handle_request_for_session(&mut session, &[json!("watch"), json!(root)], sockname)
        .envelopes();

    let subscribe = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("my_sub"),
                json!({"fields": ["name"]}),
            ],
            sockname,
        )
        .envelopes();
    assert_eq!(
        subscribe.len(),
        2,
        "subscribe should emit ack and unilateral"
    );

    let duplicate = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("my_sub"),
                json!({"fields": ["name"]}),
            ],
            sockname,
        )
        .envelopes();
    assert_eq!(
        duplicate.len(),
        2,
        "duplicate subscribe should warn and replay results"
    );

    let expected = [
        ("subscribe-initial-response", &subscribe[0]),
        ("subscribe-unilateral-envelope", &subscribe[1]),
        ("subscribe-duplicate-name-warning", &duplicate[0]),
    ];

    for (scenario_id, actual) in expected {
        let fixture = fixture_for(scenario_by_id(&manifest, scenario_id));
        let normalized = normalize_response(actual.clone(), sockname, &root);
        assert_eq!(normalized, fixture.normalized_response, "{scenario_id}");
    }
}

#[test]
fn unknown_command_fixture_matches_live_protocol_state_envelope() {
    let manifest = load_manifest();
    let mut state = ProtocolState::default();
    let actual = state
        .handle_request(&[json!("unknown-command")], "/tmp/sock")
        .into_iter()
        .next()
        .expect("unknown-command response");
    let normalized = normalize_response(actual, "/tmp/sock", Path::new("/unused-root"));

    let fixture = fixture_for(scenario_by_id(&manifest, "unknown-command-pretty"));
    assert_eq!(normalized, fixture.normalized_response);
}
