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
use watchman::protocol::ProtocolState;
use watchman::subscription::SessionHandle;

mod common;

#[derive(Deserialize)]
struct Manifest {
    scenarios: Vec<ManifestScenario>,
}

#[derive(Deserialize)]
struct ManifestScenario {
    id: String,
    fixture_file: String,
    response_encoding: String,
    normalization: Normalization,
}

/// How a live response is reduced to a fixture's `normalized_response`:
/// `remove` drops keys; `replace` maps each key to its placeholder.
#[derive(Deserialize)]
struct Normalization {
    #[serde(default)]
    remove: Vec<String>,
    replace: HashMap<String, String>,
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

/// Applies the scenario's `normalization`. The `<sockname>` and `<root>`
/// placeholders stand for a known live value and are substituted only when it
/// matches, so a wrong socket or root still fails the comparison.
fn normalize_response(
    mut value: serde_json::Value,
    scenario: &ManifestScenario,
    sockname: &str,
    root: &Path,
) -> HashMap<String, serde_json::Value> {
    let object = value.as_object_mut().expect("response should be an object");
    for key in &scenario.normalization.remove {
        object.remove(key);
    }
    let root = root.to_string_lossy();
    for (key, placeholder) in &scenario.normalization.replace {
        let known_value = match placeholder.as_str() {
            "<sockname>" => Some(sockname),
            "<root>" => Some(root.as_ref()),
            _ => None,
        };
        let matches = match (known_value, object.get(key)) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(expected), Some(live)) => live.as_str() == Some(expected),
        };
        if matches {
            object.insert(key.clone(), json!(placeholder));
        }
    }
    serde_json::from_value(value).expect("normalized response should remain an object")
}

#[test]
fn replays_bser_transport_fixtures() {
    let manifest = load_manifest();
    for id in ["bser-v1-get-sockname", "bser-v2-get-sockname"] {
        let scenario = scenario_by_id(&manifest, id);
        let fixture = fixture_for(scenario);
        let raw_bytes =
            hex::decode(fixture.response_hex.as_ref().expect("response_hex")).expect("valid hex");

        // The BSER magic is fixed by the format: 00 01 for v1, 00 02 for v2.
        let magic = match scenario.response_encoding.as_str() {
            "bser-v1" => [0x00, 0x01],
            "bser-v2" => [0x00, 0x02],
            other => panic!("unexpected response encoding {other} for {id}"),
        };
        assert_eq!(raw_bytes[..2], magic, "{id}");
        assert_eq!(
            serde_bser::frame::complete_frame_len(&raw_bytes, serde_bser::frame::Limits::RESPONSE)
                .expect("frame header"),
            Some(raw_bytes.len()),
            "{id} should be exactly one frame"
        );
        let decoded: serde_bser::value::Value =
            serde_bser::from_slice(&raw_bytes).expect("decode response frame");
        let json_value = serde_json::to_value(decoded).expect("convert decoded value");
        let object = json_value.as_object().expect("decoded bser object");
        assert!(object.contains_key("sockname"), "{id}");
        assert!(!object.contains_key("unix_domain"), "{id}");
        assert!(object.contains_key("version"), "{id}");
    }
}

#[test]
fn get_sockname_fixture_matches_live_protocol_state_envelope() {
    let manifest = load_manifest();
    let scenario = scenario_by_id(&manifest, "json-compact-get-sockname");
    let (mut state, _) = ProtocolState::restore_from_statefile(None, "/tmp/sock").unwrap();
    let actual = state
        .handle_request(&[json!("get-sockname")])
        .into_iter()
        .next()
        .expect("get-sockname response");
    let normalized = normalize_response(actual, scenario, "/tmp/sock", Path::new("/unused-root"));

    assert_eq!(normalized, fixture_for(scenario).normalized_response);
}

#[test]
fn subscribe_fixtures_match_live_protocol_state_envelopes() {
    let manifest = load_manifest();
    let (_dir, root) = common::temp_root();
    let sockname = "/tmp/protocol-fixtures.sock";
    let (mut state, _) = ProtocolState::restore_from_statefile(None, sockname).unwrap();
    let session = SessionHandle::new();
    let subscribe_request = [
        json!("subscribe"),
        json!(root),
        json!("my_sub"),
        json!({"fields": ["name"]}),
    ];

    let watched = state.handle_request_for_session(&session, &[json!("watch"), json!(root)]);
    assert!(watched[0].get("error").is_none(), "{}", watched[0]);
    let subscribe = state.handle_request_for_session(&session, &subscribe_request);
    assert_eq!(
        subscribe.len(),
        2,
        "subscribe should emit ack and unilateral"
    );
    let duplicate = state.handle_request_for_session(&session, &subscribe_request);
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
        let scenario = scenario_by_id(&manifest, scenario_id);
        let normalized = normalize_response(actual.clone(), scenario, sockname, &root);
        assert_eq!(
            normalized,
            fixture_for(scenario).normalized_response,
            "{scenario_id}"
        );
    }
}

#[test]
fn unknown_command_fixture_matches_live_protocol_state_envelope() {
    let manifest = load_manifest();
    let scenario = scenario_by_id(&manifest, "unknown-command-pretty");
    let (mut state, _) = ProtocolState::restore_from_statefile(None, "/tmp/sock").unwrap();
    let actual = state
        .handle_request(&[json!("unknown-command")])
        .into_iter()
        .next()
        .expect("unknown-command response");
    let normalized = normalize_response(actual, scenario, "/tmp/sock", Path::new("/unused-root"));

    assert_eq!(normalized, fixture_for(scenario).normalized_response);
}
