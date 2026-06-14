/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::Deserialize;
use watchman::fields::NameOnly;
use watchman::pdu::QueryResult;
use watchman::pdu::SubscribeResponse;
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
            let split_result = split_bser_frames(&raw_bytes);
            assert!(
                split_result.is_err(),
                "v1 payload should not silently decode as v2 frame"
            );
            assert!(fixture.normalized_response.contains_key("sockname"));
            assert!(fixture.normalized_response.contains_key("unix_domain"));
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
        assert!(object.contains_key("unix_domain"));
        assert!(object.contains_key("version"));
        assert!(fixture.normalized_response.contains_key("sockname"));
        assert!(fixture.normalized_response.contains_key("unix_domain"));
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
