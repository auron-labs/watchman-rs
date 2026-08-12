use std::path::{Path, PathBuf};

use crate::protocol::ProtocolError;

const fn is_unescaped(byte: u8) -> bool {
    matches!(byte,
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' |
        b'-' | b'_' | b'.' | b'~' | b'!' | b'*' | b'\'' | b'(' | b')' |
        b';' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b',' | b'/' | b'?' |
        b'#' | b'[' | b']'
    )
}

/// Percent-encode a V1 protocol argument without assuming UTF-8.
pub fn encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(bytes.len());
    for &byte in bytes {
        if is_unescaped(byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

/// Decode one V1 protocol argument.
pub fn decode(value: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        if value[index] != b'%' {
            decoded.push(value[index]);
            index += 1;
            continue;
        }
        let high = *value.get(index + 1).ok_or(ProtocolError::InvalidEncoding)?;
        let low = *value.get(index + 2).ok_or(ProtocolError::InvalidEncoding)?;
        decoded.push((hex(high)? << 4) | hex(low)?);
        index += 3;
    }
    Ok(decoded)
}

fn hex(byte: u8) -> Result<u8, ProtocolError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(ProtocolError::InvalidEncoding),
    }
}

/// Convert a decoded protocol argument into a native path without loss.
#[cfg(unix)]
pub fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;

    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

/// Windows protocol paths are Unicode. Reject invalid UTF-8 rather than
/// changing an argument while decoding it.
#[cfg(windows)]
pub fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf, ProtocolError> {
    String::from_utf8(bytes)
        .map(PathBuf::from)
        .map_err(|_| ProtocolError::InvalidPath)
}

/// Obtain native bytes for an outgoing protocol path.
#[cfg(unix)]
pub fn path_to_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;

    path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
pub fn path_to_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    path.to_str()
        .map(|value| value.as_bytes().to_vec())
        .ok_or(ProtocolError::InvalidPath)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_round_trips_non_utf8_and_uses_uppercase_hex() {
        let bytes = [b'a', b' ', b'%', 0, 0xff, b'/'];
        assert_eq!(encode(&bytes), "a%20%25%00%FF/");
        assert_eq!(decode(b"a%20%25%00%ff/").unwrap(), bytes);
    }

    #[test]
    fn encoding_rejects_incomplete_and_bad_escapes() {
        for value in [b"%".as_slice(), b"%1", b"%GG"] {
            assert!(matches!(decode(value), Err(ProtocolError::InvalidEncoding)));
        }
    }
}
