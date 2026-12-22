//! TCP protocol specification types.
//!
//! These live in netanvil-types (rather than netanvil-tcp) so that plugin crates
//! can implement conversion traits for `TcpRequestSpec` without depending on
//! the compio-based executor.

use std::net::SocketAddr;

use crate::request::ProtocolSpec;

/// Test mode for TCP connections.
///
/// Determines the protocol behavior on the wire: whether a protocol header is
/// sent, and how data flows between client and server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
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

/// Protocol-specific request specification for raw TCP load testing.
#[derive(Debug, Clone)]
pub struct TcpRequestSpec {
    /// Target address to connect to.
    pub target: SocketAddr,
    /// Raw payload bytes to send.
    pub payload: Vec<u8>,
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
#[derive(Debug, Clone, Default)]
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
