//! TCP protocol specification types.
//!
//! These live in netanvil-types (rather than netanvil-tcp) so that plugin crates
//! can implement conversion traits for `TcpRequestSpec` without depending on
//! the compio-based executor.

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::parse::{escape_bytes, unescape_bytes, ParseError};
use crate::request::ProtocolSpec;

/// Test mode for TCP connections.
///
/// Determines the protocol behavior on the wire: whether a protocol header is
/// sent, and how data flows between client and server.
///
/// Serialized as its lowercase name (see [`FromStr`] for the accepted names).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TcpTestMode {
    /// No protocol header. Send the payload, optionally read a response
    /// delimited by the framing. Works with plain echo servers, and with other
    /// services if the framing matches their protocol.
    #[default]
    Echo,
    /// Protocol header 0x01. One request and one response per transaction, of
    /// exactly the requested sizes.
    RR,
    /// Protocol header 0x02. Client sends chunks, server discards.
    Sink,
    /// Protocol header 0x03. Server sends chunks, client reads.
    Source,
    /// Protocol header 0x04. Both sides send/receive simultaneously.
    Bidir,
    /// Protocol header 0x05. Connect-Request-Response-Close per transaction.
    CRR,
}

impl fmt::Display for TcpTestMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Echo => "echo",
            Self::RR => "rr",
            Self::Sink => "sink",
            Self::Source => "source",
            Self::Bidir => "bidir",
            Self::CRR => "crr",
        })
    }
}

impl TcpTestMode {
    /// All names, for messages. The user may only know one of them.
    pub fn names(self) -> &'static str {
        match self {
            Self::Echo => "echo",
            Self::RR => "rr",
            Self::Sink => "stream/sink",
            Self::Source => "maerts/source",
            Self::Bidir => "bidir",
            Self::CRR => "crr",
        }
    }
}

impl FromStr for TcpTestMode {
    type Err = ParseError;

    /// Accepts the canonical names plus the netperf names `stream` (sink) and
    /// `maerts` (source), case-insensitively.
    fn from_str(s: &str) -> Result<Self, ParseError> {
        match s.to_lowercase().as_str() {
            "echo" => Ok(Self::Echo),
            "rr" => Ok(Self::RR),
            "stream" | "sink" => Ok(Self::Sink),
            "maerts" | "source" => Ok(Self::Source),
            "bidir" => Ok(Self::Bidir),
            "crr" => Ok(Self::CRR),
            _ => Err(ParseError(format!(
                "unknown TCP mode '{s}' (expected echo, rr, crr, stream/sink, maerts/source \
                 or bidir)"
            ))),
        }
    }
}

impl TryFrom<String> for TcpTestMode {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        s.parse()
    }
}

impl From<TcpTestMode> for String {
    fn from(mode: TcpTestMode) -> Self {
        mode.to_string()
    }
}

/// Protocol-specific request specification for raw TCP load testing.
#[derive(Debug, Clone)]
pub struct TcpRequestSpec {
    /// Target address to connect to.
    pub target: SocketAddr,
    /// Raw payload bytes to send. Requests with the same payload share it.
    pub payload: Bytes,
    /// Framing strategy for encoding the outgoing payload and decoding the
    /// incoming response.
    pub framing: TcpFraming,
    /// Whether to wait for a response after sending (Echo mode). If not,
    /// anything the server sends is read and discarded in the background.
    pub expect_response: bool,
    /// Largest response accepted for framings where the server decides the
    /// size (length-prefixed and delimiter).
    pub response_max_bytes: usize,
    /// Test mode controlling protocol behavior on this connection.
    pub mode: TcpTestMode,
    /// Request payload size in bytes for RR/CRR, and the chunk size announced
    /// to the server for Bidir. May differ from request to request.
    pub request_size: u16,
    /// Response payload size in bytes for RR/CRR/Source/Bidir. May differ from
    /// request to request.
    pub response_size: u32,
    /// Server-side latency injection in microseconds (v2 protocol header).
    pub latency_us: Option<u32>,
    /// Server-side error injection rate per 10,000 requests (v2 protocol header).
    pub error_rate: Option<u32>,
}

impl ProtocolSpec for TcpRequestSpec {}

/// Framing mode for TCP payloads.
///
/// Serialized as `raw`, `length-prefix:N`, `delimiter:BYTES` (with backslash
/// escapes) or `fixed:N`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TcpFraming {
    /// Send raw bytes and read back as many as were sent. This is only a
    /// message boundary for echo servers; use another framing for services
    /// whose replies have a different size.
    #[default]
    Raw,
    /// Length-prefixed: the first 1, 2 or 4 bytes (big-endian) encode the
    /// payload length.
    LengthPrefixed { width: u8 },
    /// Read until delimiter sequence is found (e.g., `b"\r\n"` for Redis).
    Delimiter(Vec<u8>),
    /// Fixed-size messages. Shorter payloads are padded with zeros.
    FixedSize(usize),
}

impl fmt::Display for TcpFraming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raw => f.write_str("raw"),
            Self::LengthPrefixed { width } => write!(f, "length-prefix:{width}"),
            Self::Delimiter(bytes) => write!(f, "delimiter:{}", escape_bytes(bytes)),
            Self::FixedSize(size) => write!(f, "fixed:{size}"),
        }
    }
}

impl FromStr for TcpFraming {
    type Err = ParseError;

    /// A bare `delimiter` means CRLF.
    fn from_str(s: &str) -> Result<Self, ParseError> {
        let (kind, param) = match s.split_once(':') {
            Some((kind, param)) => (kind, Some(param)),
            None => (s, None),
        };
        let framing = match (kind, param) {
            ("raw", None) => Self::Raw,
            ("length-prefix", Some(width)) => Self::LengthPrefixed {
                width: width.parse().map_err(|_| {
                    ParseError(format!(
                        "invalid framing '{s}': length-prefix width must be 1, 2 or 4"
                    ))
                })?,
            },
            ("delimiter", None) => Self::Delimiter(b"\r\n".to_vec()),
            ("delimiter", Some(bytes)) => Self::Delimiter(
                unescape_bytes(bytes)
                    .map_err(|e| ParseError(format!("invalid framing '{s}': {e}")))?,
            ),
            ("fixed", Some(size)) => Self::FixedSize(size.parse().map_err(|_| {
                ParseError(format!(
                    "invalid framing '{s}': fixed size must be a number"
                ))
            })?),
            _ => {
                return Err(ParseError(format!(
                    "unknown framing '{s}' (expected raw, length-prefix:N, delimiter, \
                     delimiter:BYTES or fixed:N)"
                )))
            }
        };
        framing
            .validate()
            .map_err(|e| ParseError(format!("invalid framing '{s}': {e}")))?;
        Ok(framing)
    }
}

impl TcpFraming {
    /// Check that the parameters describe a framing that can delimit messages.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::LengthPrefixed { width } if !matches!(width, 1 | 2 | 4) => Err(format!(
                "length-prefix width must be 1, 2 or 4, got {width}"
            )),
            Self::Delimiter(bytes) if bytes.is_empty() => Err("delimiter must not be empty".into()),
            Self::FixedSize(0) => Err("fixed size must be greater than zero".into()),
            _ => Ok(()),
        }
    }
}

impl TryFrom<String> for TcpFraming {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        s.parse()
    }
}

impl From<TcpFraming> for String {
    fn from(framing: TcpFraming) -> Self {
        framing.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_names_roundtrip() {
        use TcpTestMode::*;
        for mode in [Echo, RR, Sink, Source, Bidir, CRR] {
            assert_eq!(mode.to_string().parse(), Ok(mode));
        }
        assert_eq!("stream".parse(), Ok(Sink));
        assert_eq!("MAERTS".parse(), Ok(Source));
        assert!("ech".parse::<TcpTestMode>().is_err());
        assert!("".parse::<TcpTestMode>().is_err());
    }

    #[test]
    fn framing_roundtrips_through_json() {
        for framing in [
            TcpFraming::Raw,
            TcpFraming::LengthPrefixed { width: 2 },
            TcpFraming::Delimiter(vec![0, b':', b'\\', 0xff]),
            TcpFraming::FixedSize(64),
        ] {
            let json = serde_json::to_string(&framing).unwrap();
            assert_eq!(serde_json::from_str::<TcpFraming>(&json).unwrap(), framing);
        }
        assert_eq!(
            "delimiter".parse(),
            Ok(TcpFraming::Delimiter(b"\r\n".to_vec()))
        );
    }

    #[test]
    fn bad_framing_is_an_error() {
        for input in [
            "",
            "rawr",
            "raw:1",
            "length-prefix",
            "length-prefix:3",
            "length-prefix:x",
            "delimiter:",
            "delimiter:\\q",
            "fixed",
            "fixed:0",
            "fixed:-1",
        ] {
            assert!(input.parse::<TcpFraming>().is_err(), "{input:?}");
        }
    }
}
