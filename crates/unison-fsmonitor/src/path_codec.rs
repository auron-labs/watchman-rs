use std::path::{Path, PathBuf};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode, percent_encode};

use crate::protocol::ProtocolError;

/// Everything except alphanumerics, `-_.~` and the URI reserved characters
/// `!*'();:@&=+$,/?#[]`, which the helper has always sent literally. The set
/// is part of the wire format: escaping more would change every path sent.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'!')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b';')
    .remove(b':')
    .remove(b'@')
    .remove(b'&')
    .remove(b'=')
    .remove(b'+')
    .remove(b'$')
    .remove(b',')
    .remove(b'/')
    .remove(b'?')
    .remove(b'#')
    .remove(b'[')
    .remove(b']');

/// Percent-encode a V1 protocol argument without assuming UTF-8.
pub fn encode(bytes: &[u8]) -> String {
    percent_encode(bytes, ESCAPED).to_string()
}

/// Decode one V1 protocol argument. Unlike `percent_decode`, a `%` that is
/// not followed by two hex digits is an error rather than a literal.
pub fn decode(value: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    let mut rest = value;
    while let Some(percent) = rest.iter().position(|&byte| byte == b'%') {
        match rest.get(percent + 1..percent + 3) {
            Some([high, low]) if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {
                rest = &rest[percent + 3..];
            }
            _ => return Err(ProtocolError::InvalidEncoding),
        }
    }
    Ok(percent_decode(value).collect())
}

/// Convert a decoded protocol argument into a native path without loss.
#[cfg(unix)]
pub fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf, ProtocolError> {
    use std::os::unix::ffi::OsStringExt;

    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

/// Windows protocol paths are Unicode. Reject invalid UTF-8 rather than
/// changing an argument while decoding it.
#[cfg(windows)]
pub fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf, ProtocolError> {
    String::from_utf8(bytes)
        .map(PathBuf::from)
        .map_err(|_| ProtocolError::InvalidPath)
}

#[cfg(unix)]
pub fn path_to_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    use std::os::unix::ffi::OsStrExt;

    Ok(path.as_os_str().as_bytes().to_vec())
}

/// Unison paths always use '/' separators, so a PathBuf on Windows must
/// render its components that way instead of leaking the native '\'
/// separator.
#[cfg(windows)]
pub fn path_to_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    use std::path::Component;

    let mut rendered = String::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            return Err(ProtocolError::InvalidPath);
        };
        if !rendered.is_empty() {
            rendered.push('/');
        }
        rendered.push_str(part.to_str().ok_or(ProtocolError::InvalidPath)?);
    }
    Ok(rendered.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes Unison leaves literal, listed independently of `ESCAPED`.
    const LITERAL: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.~!*'();:@&=+$,/?#[]";

    #[test]
    fn every_byte_is_literal_or_uppercase_hex_escaped() {
        for byte in 0..=u8::MAX {
            let expected = if LITERAL.contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            };
            assert_eq!(encode(&[byte]), expected, "byte {byte:#04x}");
            assert_eq!(decode(expected.as_bytes()).unwrap(), [byte]);
        }
    }

    #[test]
    fn decoding_accepts_lowercase_hex() {
        assert_eq!(decode(b"a%20%25%00%ff/").unwrap(), b"a %\0\xff/");
    }

    #[test]
    fn decoding_rejects_incomplete_and_bad_escapes() {
        for value in [b"%".as_slice(), b"%1", b"%GG", b"ok%2", b"%41%"] {
            assert!(
                matches!(decode(value), Err(ProtocolError::InvalidEncoding)),
                "{value:?}"
            );
        }
    }
}
