use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode, percent_encode};

pub const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;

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
fn encode(bytes: &[u8]) -> String {
    percent_encode(bytes, ESCAPED).to_string()
}

/// Decode one V1 protocol argument. Unlike `percent_decode`, a `%` that is
/// not followed by two hex digits is an error rather than a literal.
fn decode(value: &[u8]) -> Result<Vec<u8>, ProtocolError> {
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Version,
    Debug,
    Start {
        replica: Vec<u8>,
        fspath: Vec<u8>,
        path: Vec<u8>,
    },
    Dir(Vec<u8>),
    Link(Vec<u8>),
    Done,
    Wait(Vec<u8>),
    Changes(Vec<u8>),
    Reset(Vec<u8>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Response {
    Version(u8),
    Ok,
    Changes(Vec<u8>),
    Recursive(Vec<u8>),
    Done,
    Error(String),
}

impl Response {
    /// The newline-terminated protocol line for this response.
    pub fn encode(&self) -> String {
        match self {
            Self::Version(version) => format!("VERSION {version}\n"),
            Self::Ok => "OK\n".to_owned(),
            Self::Changes(replica) => format!("CHANGES {}\n", encode(replica)),
            Self::Recursive(path) => format!("RECURSIVE {}\n", encode(path)),
            Self::Done => "DONE\n".to_owned(),
            Self::Error(message) => format!("ERROR {}\n", encode(message.as_bytes())),
        }
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ProtocolError {
    #[error("invalid percent encoding")]
    InvalidEncoding,
    #[error("invalid path")]
    InvalidPath,
    #[error("line exceeds maximum length")]
    LineTooLong,
    #[error("argument exceeds maximum length")]
    ArgumentTooLong,
    #[error("unknown command")]
    UnknownCommand,
    #[error("bad command arity")]
    BadArity,
    #[error("unsupported protocol version")]
    UnsupportedVersion,
    #[error("invalid command state")]
    InvalidState,
    #[error("backend error")]
    Backend,
}

#[derive(Debug, Error)]
pub enum ReadLineError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
}

/// Read one newline-terminated line without its newline, buffering at most
/// `MAX_LINE_BYTES` before failing. An unterminated final line is returned
/// as a line; `None` means end of input.
///
/// `line` carries a partially read line across calls, so a caller may drop
/// this future (for example in `select!`) and call again without losing input.
pub async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, ReadLineError> {
    loop {
        let budget = (MAX_LINE_BYTES + 1 - line.len()) as u64;
        let read = (&mut *reader).take(budget).read_until(b'\n', line).await?;
        if line.last() == Some(&b'\n') {
            line.pop();
            return Ok(Some(std::mem::take(line)));
        }
        if line.len() > MAX_LINE_BYTES {
            return Err(ProtocolError::LineTooLong.into());
        }
        if read == 0 {
            return Ok((!line.is_empty()).then(|| std::mem::take(line)));
        }
    }
}

/// Parse exactly one newline-stripped V1 protocol line.
///
/// `read_line` bounds `line` to `MAX_LINE_BYTES`.
pub fn parse(line: &[u8]) -> Result<Command, ProtocolError> {
    let mut words = line.split(|byte| *byte == b' ');
    let command = words.next().unwrap_or_default();
    let arguments = words
        .map(|value| {
            let decoded = decode(value)?;
            if decoded.len() > MAX_ARGUMENT_BYTES {
                return Err(ProtocolError::ArgumentTooLong);
            }
            Ok(decoded)
        })
        .collect::<Result<Vec<_>, _>>()?;
    #[expect(
        clippy::match_same_arms,
        reason = "each command keeps its arity error beside its accepted form"
    )]
    match (command, arguments.as_slice()) {
        (b"VERSION", [version]) if version.as_slice() == b"1" => Ok(Command::Version),
        (b"VERSION", [_]) => Err(ProtocolError::UnsupportedVersion),
        (b"VERSION", _) => Err(ProtocolError::BadArity),
        (b"DEBUG", []) => Ok(Command::Debug),
        (b"DEBUG", _) => Err(ProtocolError::BadArity),
        (b"START", [replica, fspath, path]) => Ok(Command::Start {
            replica: replica.clone(),
            fspath: fspath.clone(),
            path: path.clone(),
        }),
        (b"START", _) => Err(ProtocolError::BadArity),
        (b"DIR", [path]) => Ok(Command::Dir(path.clone())),
        (b"DIR", _) => Err(ProtocolError::BadArity),
        (b"LINK", [path]) => Ok(Command::Link(path.clone())),
        (b"LINK", _) => Err(ProtocolError::BadArity),
        (b"DONE", []) => Ok(Command::Done),
        (b"DONE", _) => Err(ProtocolError::BadArity),
        (b"WAIT", [replica]) => Ok(Command::Wait(replica.clone())),
        (b"WAIT", _) => Err(ProtocolError::BadArity),
        (b"CHANGES", [replica]) => Ok(Command::Changes(replica.clone())),
        (b"CHANGES", _) => Err(ProtocolError::BadArity),
        (b"RESET", [replica]) => Ok(Command::Reset(replica.clone())),
        (b"RESET", _) => Err(ProtocolError::BadArity),
        _ => Err(ProtocolError::UnknownCommand),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_encodes_commands_losslessly() {
        assert_eq!(
            parse(b"START r%20one /root source/path").unwrap(),
            Command::Start {
                replica: b"r one".to_vec(),
                fspath: b"/root".to_vec(),
                path: b"source/path".to_vec(),
            }
        );
        assert_eq!(
            Response::Changes(b"r one".to_vec()).encode(),
            "CHANGES r%20one\n"
        );
    }

    #[test]
    fn parses_every_v1_command_and_rejects_each_wrong_arity() {
        for line in [
            b"VERSION 1".as_slice(),
            b"DEBUG".as_slice(),
            b"START replica /root .".as_slice(),
            b"DIR source".as_slice(),
            b"LINK linked".as_slice(),
            b"DONE".as_slice(),
            b"WAIT replica".as_slice(),
            b"CHANGES replica".as_slice(),
            b"RESET replica".as_slice(),
        ] {
            assert!(parse(line).is_ok(), "{line:?}");
        }
        for line in [
            b"VERSION".as_slice(),
            b"VERSION 1 1".as_slice(),
            b"DEBUG extra".as_slice(),
            b"START replica /root".as_slice(),
            b"DIR".as_slice(),
            b"DIR one two".as_slice(),
            b"LINK".as_slice(),
            b"LINK one two".as_slice(),
            b"DONE extra".as_slice(),
            b"WAIT".as_slice(),
            b"CHANGES".as_slice(),
            b"RESET".as_slice(),
        ] {
            assert_eq!(parse(line), Err(ProtocolError::BadArity), "{line:?}");
        }
    }

    #[test]
    fn rejects_unsupported_versions_and_unknown_commands() {
        assert_eq!(parse(b"VERSION 2"), Err(ProtocolError::UnsupportedVersion));
        assert_eq!(parse(b"BOGUS"), Err(ProtocolError::UnknownCommand));
        assert_eq!(parse(b""), Err(ProtocolError::UnknownCommand));
    }

    #[test]
    fn rejects_arguments_over_their_limit() {
        let argument = "x".repeat(MAX_ARGUMENT_BYTES + 1);
        assert_eq!(
            parse(format!("DIR {argument}").as_bytes()),
            Err(ProtocolError::ArgumentTooLong)
        );
    }

    async fn read_all(mut input: &[u8]) -> Result<Vec<Vec<u8>>, ReadLineError> {
        let mut line = Vec::new();
        let mut lines = Vec::new();
        while let Some(next) = read_line(&mut input, &mut line).await? {
            lines.push(next);
        }
        Ok(lines)
    }

    #[tokio::test]
    async fn read_line_splits_on_newlines_and_returns_an_unterminated_tail() {
        assert_eq!(
            read_all(b"VERSION 1\n\nDONE").await.unwrap(),
            [b"VERSION 1".to_vec(), Vec::new(), b"DONE".to_vec()]
        );
        assert_eq!(read_all(b"").await.unwrap(), [] as [std::vec::Vec<u8>; 0]);
    }

    #[tokio::test]
    async fn read_line_accepts_exactly_the_maximum_and_rejects_one_more() {
        let longest = vec![b'x'; MAX_LINE_BYTES];
        let mut input = longest.clone();
        input.push(b'\n');
        assert_eq!(
            read_all(&input).await.unwrap(),
            std::slice::from_ref(&longest)
        );
        assert_eq!(read_all(&longest).await.unwrap(), [longest]);

        let too_long = vec![b'x'; MAX_LINE_BYTES + 1];
        assert!(matches!(
            read_all(&too_long).await,
            Err(ReadLineError::Protocol(ProtocolError::LineTooLong))
        ));
        let mut terminated = too_long;
        terminated.push(b'\n');
        assert!(matches!(
            read_all(&terminated).await,
            Err(ReadLineError::Protocol(ProtocolError::LineTooLong))
        ));
    }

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
