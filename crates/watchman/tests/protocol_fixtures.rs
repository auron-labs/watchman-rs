/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::json;
use watchman::fields::NameOnly;
use watchman::pdu::QueryResult;
use watchman::pdu::SubscribeResponse;
use watchman::protocol::ProtocolState;
use watchman::session::ClientSession;
use watchman::test_support::decode_bser;
use watchman::test_support::decode_bser_value;
use watchman::test_support::split_bser_frames;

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
    raw_assert_keys: Option<Vec<String>>,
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

fn decode_hex(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    assert_eq!(bytes.len() % 2, 0, "hex strings must be even length");
    bytes
        .chunks(2)
        .map(|chunk| {
            let as_str = std::str::from_utf8(chunk).expect("valid utf8 hex");
            u8::from_str_radix(as_str, 16).expect("valid hex byte")
        })
        .collect()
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

fn unique_temp_root(name: &str) -> std::path::PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "watchman-protocol-fixtures-{name}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp root should be created");
    // The daemon canonicalizes watched roots, so fixtures compare against the
    // canonical path on platforms where the temp dir is a symlink.
    fs::canonicalize(&root).expect("temp root should be canonicalizable")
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
    for wanted in ["bser-v1-get-sockname", "bser-v2-get-sockname"] {
        let scenario = manifest
            .scenarios
            .iter()
            .find(|item| item.id == wanted)
            .expect("bser get-sockname scenario");
        assert!(
            matches!(
                scenario.response_encoding.as_deref(),
                Some("bser-v1") | Some("bser-v2")
            ),
            "unexpected response encoding for {}",
            scenario.id
        );
        let fixture = fixture_for(scenario);
        let raw_bytes = decode_hex(fixture.response_hex.as_ref().expect("response_hex"));
        if scenario.id == "bser-v1-get-sockname" {
            let frames = split_bser_frames(&raw_bytes).expect("split v1 response frame");
            assert_eq!(frames.len(), 1, "v1 response should contain one frame");
            let decoded = decode_bser_value(frames[0].as_ref()).expect("decode v1 response frame");
            let json_value = serde_json::to_value(decoded).expect("convert decoded value");
            let object = json_value.as_object().expect("decoded v1 bser object");
            assert!(object.contains_key("sockname"));
            assert!(!object.contains_key("unix_domain"));
            assert!(object.contains_key("version"));
            assert!(fixture.normalized_response.contains_key("sockname"));
            assert!(!fixture.normalized_response.contains_key("unix_domain"));
            continue;
        }

        let decoded = match split_bser_frames(&raw_bytes) {
            Ok(frames) => {
                assert_eq!(
                    frames.len(),
                    1,
                    "{} should decode to exactly one frame",
                    scenario.id
                );
                decode_bser_value(frames[0].as_ref()).expect("decode response frame")
            }
            Err(_) => decode_bser_value(&raw_bytes).expect("decode full bser payload"),
        };
        let json_value = serde_json::to_value(decoded).expect("convert decoded value");
        let object = json_value.as_object().expect("decoded bser object");
        assert!(object.contains_key("sockname"));
        assert!(!object.contains_key("unix_domain"));
        assert!(object.contains_key("version"));
        assert!(fixture.normalized_response.contains_key("sockname"));
        assert!(!fixture.normalized_response.contains_key("unix_domain"));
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
fn asserts_unilateral_envelope_fixture() {
    let manifest = load_manifest();
    let scenario = manifest
        .scenarios
        .into_iter()
        .find(|item| item.id == "subscribe-unilateral-envelope")
        .expect("subscribe-unilateral-envelope scenario");

    let fixture = fixture_for(&scenario);
    assert_eq!(
        fixture
            .normalized_response
            .get("unilateral")
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    assert!(fixture.normalized_response.contains_key("subscription"));

    let response = serde_bser::ser::serialize(Vec::new(), fixture.normalized_response)
        .expect("serialize fixture");
    let _: QueryResult<NameOnly> = decode_bser(&response).expect("typed unilateral decode");
}

#[test]
fn asserts_warning_and_error_raw_envelopes() {
    let manifest = load_manifest();
    for scenario_id in [
        "subscribe-initial-response",
        "subscribe-unilateral-envelope",
    ] {
        let scenario = manifest
            .scenarios
            .iter()
            .find(|item| item.id == scenario_id)
            .expect("scenario present");
        let expected_keys = scenario
            .raw_assert_keys
            .as_ref()
            .expect("scenario should declare raw_assert_keys");
        let fixture = fixture_for(scenario);
        for key in expected_keys {
            assert!(
                fixture.normalized_response.contains_key(key),
                "{} missing expected key {}",
                scenario_id,
                key
            );
        }
    }

    let warning_fixture: FixtureEnvelope = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/protocol/subscribe-duplicate-name-warning.json"),
        )
        .expect("warning fixture"),
    )
    .expect("valid warning fixture");
    assert!(warning_fixture.normalized_response.contains_key("warning"));
    assert!(
        warning_fixture
            .normalized_response
            .contains_key("subscribe")
    );

    let error_fixture: FixtureEnvelope = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/protocol/unknown-command-pretty.json"),
        )
        .expect("error fixture"),
    )
    .expect("valid error fixture");
    assert!(error_fixture.normalized_response.contains_key("error"));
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
    let root = unique_temp_root("subscribe");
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

    let _ = fs::remove_dir_all(root);
}
