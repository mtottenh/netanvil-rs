//! Serializable mirror types for crossing the plugin boundary.
//!
//! These types mirror netanvil_types::RequestContext and HttpRequestSpec but are
//! fully serializable (no Instant fields). The plugin runtimes convert
//! between these and the real types at the boundary.

use serde::{Deserialize, Serialize};

use crate::error::PluginError;

/// Serializable version of RequestContext for passing to plugins.
/// Instant fields are replaced with elapsed_ns (nanoseconds since test start).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRequestContext {
    pub request_id: u64,
    pub core_id: usize,
    pub is_sampled: bool,
    pub session_id: Option<u64>,
}

/// Serializable version of HttpRequestSpec returned by plugins.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginHttpRequestSpec {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl PluginHttpRequestSpec {
    /// Convert to the real HttpRequestSpec type. Methods are case-insensitive;
    /// custom ones are allowed as long as they are valid HTTP tokens.
    pub fn into_http_request_spec(self) -> Result<netanvil_types::HttpRequestSpec, PluginError> {
        let method = self.method.to_uppercase().parse().map_err(|_| {
            PluginError::InvalidResponse(format!("invalid HTTP method '{}'", self.method))
        })?;
        Ok(netanvil_types::HttpRequestSpec {
            method,
            url: self.url,
            headers: self.headers,
            body: self.body.map(Into::into),
            ..Default::default()
        })
    }
}

impl From<&netanvil_types::RequestContext> for PluginRequestContext {
    fn from(ctx: &netanvil_types::RequestContext) -> Self {
        Self {
            request_id: ctx.request_id,
            core_id: ctx.core_id,
            is_sampled: ctx.is_sampled,
            session_id: ctx.session_id,
        }
    }
}

// ---------------------------------------------------------------------------
// Binary protocol types for zero-copy plugin communication.
// ---------------------------------------------------------------------------

/// Fixed-layout context for zero-copy passing to WASM plugin runtimes.
///
/// Layout is deterministic on all targets (`repr(C)`, explicit padding).
/// The host writes this directly into WASM linear memory; the guest reads
/// it via pointer cast. No serialization overhead.
///
/// Flags byte: bit 0 = `is_sampled`, bit 1 = `has_session_id`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RawContext {
    pub request_id: u64, // offset 0
    pub core_id: u32,    // offset 8
    pub flags: u8,       // offset 12
    pub _pad: [u8; 3],   // offset 13 — align session_id
    pub session_id: u64, // offset 16
}
// Total: 24 bytes

const _: () = assert!(std::mem::size_of::<RawContext>() == 24);

impl RawContext {
    pub fn from_context(ctx: &netanvil_types::RequestContext) -> Self {
        let mut flags = 0u8;
        if ctx.is_sampled {
            flags |= 0x01;
        }
        let session_id = match ctx.session_id {
            Some(id) => {
                flags |= 0x02;
                id
            }
            None => 0,
        };
        Self {
            request_id: ctx.request_id,
            core_id: ctx.core_id as u32,
            flags,
            _pad: [0; 3],
            session_id,
        }
    }

    /// View as raw bytes for direct memory copy.
    pub fn as_bytes(&self) -> &[u8; 24] {
        // Safety: RawContext is repr(C) with no uninitialized padding
        // (_pad is explicitly zeroed in from_context).
        unsafe { &*(self as *const Self as *const [u8; 24]) }
    }
}

/// Plugin response configuration — what data the plugin needs in `on_response`.
///
/// Detected by probing for a `response_config()` function in the plugin
/// (Lua table, WASM export, Rhai function). When absent but `on_response`
/// exists, defaults to `headers: true, body: false`.
///
/// This controls both what the executor captures AND what gets serialized
/// to the plugin boundary, avoiding work for data the plugin won't use.
#[derive(Debug, Clone, Copy)]
pub struct ResponseConfig {
    /// Whether to include response headers in the on_response callback.
    pub headers: bool,
    /// Whether to include response body in the on_response callback.
    pub body: bool,
}

impl Default for ResponseConfig {
    fn default() -> Self {
        Self {
            headers: false,
            body: false,
        }
    }
}

impl ResponseConfig {
    /// Default when on_response exists but response_config doesn't:
    /// headers enabled (most common need), body disabled (expensive).
    pub fn on_response_default() -> Self {
        Self {
            headers: true,
            body: false,
        }
    }
}

/// Fixed-layout result for zero-copy passing to WASM plugins.
///
/// Mirrors `RawContext` but for the response path. The fixed numeric fields
/// are written as a repr(C) struct (40-byte memcpy, zero serialization).
/// Variable-length data (error string, headers, body) is postcard-encoded
/// after the fixed portion, controlled by `ResponseConfig`.
///
/// Guest memory layout: `[RawResult: 40 bytes][postcard var data: N bytes]`
///
/// Flags byte: bit 0 = has_error, bit 1 = has_var_data.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RawResult {
    pub request_id: u64,    // offset 0
    pub status: u16,        // offset 8
    pub flags: u8,          // offset 10
    pub _pad: [u8; 5],      // offset 11 — align latency_ns
    pub latency_ns: u64,    // offset 16
    pub bytes_sent: u64,    // offset 24
    pub response_size: u64, // offset 32
}
// Total: 40 bytes

const _: () = assert!(std::mem::size_of::<RawResult>() == 40);

/// Flags for RawResult.
pub const RAW_RESULT_HAS_ERROR: u8 = 0x01;
pub const RAW_RESULT_HAS_VAR_DATA: u8 = 0x02;

impl RawResult {
    pub fn from_execution_result(result: &netanvil_types::ExecutionResult) -> Self {
        let mut flags = 0u8;
        if result.error.is_some() {
            flags |= RAW_RESULT_HAS_ERROR;
        }
        Self {
            request_id: result.request_id,
            status: result.status.unwrap_or(0),
            flags,
            _pad: [0; 5],
            latency_ns: result.timing.total.as_nanos() as u64,
            bytes_sent: result.bytes_sent,
            response_size: result.response_size,
        }
    }

    /// View as raw bytes for direct memory copy.
    pub fn as_bytes(&self) -> &[u8; 40] {
        // Safety: RawResult is repr(C) with no uninitialized padding
        // (_pad is explicitly zeroed in from_execution_result).
        unsafe { &*(self as *const Self as *const [u8; 40]) }
    }
}

/// Variable-length response data, postcard-encoded after `RawResult`.
///
/// Only serialized when `ResponseConfig` indicates the plugin needs it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseVarData {
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Option<Vec<u8>>,
}

/// Serializable version of TcpRequestSpec returned by plugins.
///
/// Framing, mode and sizes come from the test configuration. An optional
/// `target` string may follow this struct on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginTcpSpec {
    /// Payload bytes or UTF-8 string to send.
    #[serde(default)]
    pub payload: Vec<u8>,
    /// Payload as a UTF-8 string (alternative to raw bytes).
    /// If both `payload` and `payload_str` are set, `payload_str` takes priority.
    #[serde(default)]
    pub payload_str: Option<String>,
}

impl PluginTcpSpec {
    pub(crate) fn into_payload(self) -> Vec<u8> {
        self.payload_str.map_or(self.payload, String::into_bytes)
    }
}

/// Serializable DNS query spec returned by plugins. An optional `target`
/// string may follow this struct on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDnsSpec {
    pub query_name: String,
    #[serde(default = "default_query_type")]
    pub query_type: String,
    #[serde(default = "default_true")]
    pub recursion: bool,
    #[serde(default)]
    pub dnssec: bool,
}

fn default_query_type() -> String {
    "A".into()
}

fn default_true() -> bool {
    true
}

/// Serializable UDP datagram spec returned by plugins.
///
/// Response settings come from the test configuration. An optional `target`
/// string may follow this struct on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginUdpSpec {
    /// Payload bytes to send.
    #[serde(default)]
    pub payload: Vec<u8>,
    /// Payload as a UTF-8 string (alternative to raw bytes).
    /// If both `payload` and `payload_str` are set, `payload_str` takes priority.
    #[serde(default)]
    pub payload_str: Option<String>,
}

impl PluginUdpSpec {
    pub(crate) fn into_payload(self) -> Vec<u8> {
        self.payload_str.map_or(self.payload, String::into_bytes)
    }
}

/// Serializable Redis command spec returned by plugins.
///
/// Auth and database come from the test configuration. An optional `target`
/// string may follow this struct on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRedisSpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}
