#![cfg(test)]
use watchman_client::Value;
use watchman_client::test_support::{decode_bser_value, decode_hex_fixture, split_bser_frames};

fn corpus_frame(name: &str) -> Vec<u8> {
    let fixture = match name {
        "success" => include_str!("../../../tests/protocol-corpus/success-envelope.hex"),
        "error" => include_str!("../../../tests/protocol-corpus/error-envelope.hex"),
        _ => panic!("unknown protocol corpus fixture {name}"),
    };
    decode_hex_fixture(fixture)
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

/// Corrupting valid frames must never panic, and whatever the splitter does
/// return must be a verbatim prefix of its input.
#[test]
fn corrupted_corpus_frames_split_without_panicking() {
    let valid = [corpus_frame("success"), corpus_frame("error")].concat();
    let mut state = 0xbb67_ae85_84ca_a73b_u64;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 32) as usize
    };

    for _ in 0..5_000 {
        let mut input = valid.clone();
        for _ in 0..=next() % 3 {
            let index = next() % input.len();
            input[index] = next().to_le_bytes()[0];
        }
        input.truncate(next() % (input.len() + 1));

        if let Ok(frames) = split_bser_frames(&input) {
            let consumed: usize = frames.iter().map(bytes::Bytes::len).sum();
            assert_eq!(frames.concat(), input[..consumed]);
        }
    }
}
