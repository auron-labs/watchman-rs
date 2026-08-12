use serde_json::json;
use watchman_client::Value;
use watchman_client::test_support::{decode_bser_value, split_bser_frames};

#[test]
fn split_bser_frames_preserves_multiple_complete_messages() {
    let messages = [json!({"version": "1.0"}), json!({"watch": "/repo"})];
    let mut bytes = Vec::new();

    for message in &messages {
        serde_bser::ser::serialize(&mut bytes, message).expect("serialize fixture message");
    }

    let frames = split_bser_frames(&bytes).expect("split complete frames");
    let decoded: Vec<Value> = frames
        .iter()
        .map(|frame| decode_bser_value(frame).expect("decode split frame"))
        .collect();
    let expected: Vec<Value> = messages
        .iter()
        .map(|message| {
            let mut encoded = Vec::new();
            serde_bser::ser::serialize(&mut encoded, message).expect("serialize expected frame");
            serde_bser::from_slice(&encoded).expect("decode expected frame")
        })
        .collect();

    assert_eq!(decoded, expected);
}
