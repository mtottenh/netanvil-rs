//! UDP protocol specification types.
//!
//! These live in netanvil-types (rather than netanvil-udp) so that plugin crates
//! can implement conversion traits for `UdpRequestSpec` without depending on
//! the compio-based executor.

use std::net::SocketAddr;

use bytes::Bytes;

use crate::request::ProtocolSpec;

/// A UDP datagram to send.
#[derive(Debug, Clone)]
pub struct UdpRequestSpec {
    /// Target socket address.
    pub target: SocketAddr,
    /// Payload bytes to send. Requests with the same payload share it.
    pub payload: Bytes,
    /// Whether to wait for a response datagram.
    pub expect_response: bool,
    /// Maximum response datagram size in bytes.
    pub response_max_bytes: usize,
}

impl ProtocolSpec for UdpRequestSpec {}
