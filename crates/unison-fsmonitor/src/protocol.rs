use thiserror::Error;

use crate::path_codec::{decode, encode};

pub const MAX_LINE_BYTES: usize = 64 * 1024;
pub const MAX_ARGUMENT_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Version(u8),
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
    pub fn encode(&self) -> String {
        match self {
            Self::Version(version) => format!("VERSION {version}"),
            Self::Ok => "OK".to_owned(),
            Self::Changes(replica) => format!("CHANGES {}", encode(replica)),
            Self::Recursive(path) => format!("RECURSIVE {}", encode(path)),
            Self::Done => "DONE".to_owned(),
            Self::Error(message) => format!("ERROR {}", encode(message.as_bytes())),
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

/// Parse exactly one newline-stripped V1 protocol line.
pub fn parse(line: &[u8]) -> Result<Command, ProtocolError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(ProtocolError::LineTooLong);
    }
    let words: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
    let (command, arguments) = words.split_first().ok_or(ProtocolError::UnknownCommand)?;
    let arguments = arguments
        .iter()
        .map(|value| {
            let decoded = decode(value)?;
            if decoded.len() > MAX_ARGUMENT_BYTES {
                return Err(ProtocolError::ArgumentTooLong);
            }
            Ok(decoded)
        })
        .collect::<Result<Vec<_>, _>>()?;
    match (*command, arguments.as_slice()) {
        (b"VERSION", [version]) if version.as_slice() == b"1" => Ok(Command::Version(1)),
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
            "CHANGES r%20one"
        );
    }

    #[test]
    fn rejects_bad_command_shapes() {
        assert_eq!(parse(b"DIR"), Err(ProtocolError::BadArity));
        assert_eq!(parse(b"VERSION 2"), Err(ProtocolError::UnsupportedVersion));
        assert_eq!(parse(b"BOGUS"), Err(ProtocolError::UnknownCommand));
    }

    #[test]
    fn parses_every_v1_command_and_rejects_each_wrong_arity() {
        for line in [
            b"DEBUG".as_slice(),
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
            b"DEBUG extra".as_slice(),
            b"DIR one two".as_slice(),
            b"LINK one two".as_slice(),
            b"DONE extra".as_slice(),
            b"WAIT".as_slice(),
            b"CHANGES".as_slice(),
            b"RESET".as_slice(),
        ] {
            assert_eq!(parse(line), Err(ProtocolError::BadArity), "{line:?}");
        }
    }
}
