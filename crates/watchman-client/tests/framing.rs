use watchman_client::Value;
use watchman_client::test_support::{decode_bser_value, decode_hex_fixture, split_bser_frames};

fn corpus_frame(name: &str) -> Vec<u8> {
    let fixture = match name {
        "success" => include_str!("../../../tests/protocol-corpus/success-envelope.hex"),
        "error" => include_str!("../../../tests/protocol-corpus/error-envelope.hex"),
        "unilateral" => include_str!("../../../tests/protocol-corpus/unilateral-envelope.hex"),
        "byte-string" => include_str!("../../../tests/protocol-corpus/byte-string.hex"),
        "singleton" => include_str!("../../../tests/protocol-corpus/singleton-result.hex"),
        _ => panic!("unknown protocol corpus fixture {name}"),
    };
    decode_hex_fixture(fixture)
}

#[test]
fn corpus_frames_decode_and_preserve_envelope_shapes() {
    for (name, field) in [
        ("success", "version"),
        ("error", "error"),
        ("unilateral", "unilateral"),
        ("byte-string", "name"),
        ("singleton", "files"),
    ] {
        let frame = corpus_frame(name);
        let decoded = decode_bser_value(&frame).expect("decode corpus frame");
        let Value::Object(fields) = decoded else {
            panic!("{name} corpus frame should be an object");
        };
        assert!(fields.contains_key(field), "{name} missing {field}");
    }
}

#[test]
fn split_bser_frames_handles_fragmented_and_coalesced_corpus_frames() {
    let success = corpus_frame("success");
    let error = corpus_frame("error");

    for split_at in 0..success.len() {
        let mut fragmented = success[..split_at].to_vec();
        assert!(
            split_bser_frames(&fragmented)
                .expect("fragment should be valid framing")
                .is_empty(),
            "split at {split_at} produced an incomplete frame"
        );
        fragmented.extend_from_slice(&success[split_at..]);
        let frames = split_bser_frames(&fragmented).expect("completed fragment should split");
        assert_eq!(frames.len(), 1, "split at {split_at}");
    }

    let mut bytes = success;
    bytes.extend_from_slice(&error);
    let frames = split_bser_frames(&bytes).expect("split complete frames");
    assert_eq!(frames.len(), 2);
    assert!(matches!(
        decode_bser_value(&frames[0]),
        Ok(Value::Object(fields)) if fields.contains_key("version")
    ));
    assert!(matches!(
        decode_bser_value(&frames[1]),
        Ok(Value::Object(fields)) if fields.contains_key("error")
    ));
}

#[test]
fn split_bser_frames_rejects_malformed_corpus_boundaries() {
    for fixture in [
        include_str!("../../../tests/protocol-corpus/malformed-negative-nested-length.hex"),
        include_str!("../../../tests/protocol-corpus/malformed-payload-boundary.hex"),
    ] {
        let frame = decode_hex_fixture(fixture);
        let frames = split_bser_frames(&frame).expect("outer frame is complete");
        assert_eq!(frames.len(), 1);
        assert!(decode_bser_value(&frames[0]).is_err());
    }
}

#[test]
#[ignore = "scheduled bounded framing fuzz regression"]
fn bounded_framing_fuzz_regression() {
    let mut state = 0xbb67_ae85_84ca_a73b_u64;
    for _ in 0..20_000 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let len = (state as usize % 256) + 1;
        let mut input = vec![0; len];
        for byte in &mut input {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *byte = (state >> 32) as u8;
        }
        let _ = split_bser_frames(&input);
    }
}
