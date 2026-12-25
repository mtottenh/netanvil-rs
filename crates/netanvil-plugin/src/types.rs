//! Serializable mirror types for crossing the plugin boundary.
//!
//! These types mirror netanvil_types::RequestContext and HttpRequestSpec but are
//! fully serializable (no Instant fields). The plugin runtimes convert
//! between these and the real types at the boundary.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use netanvil_types::Protocol;

use crate::error::{PluginError, Result};
use crate::spec::{wrong_type, OutputFields};

/// Serializable version of RequestContext for passing to plugins.
/// Instant fields are replaced with elapsed_ns (nanoseconds since test start).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRequestContext {
    pub request_id: u64,
    pub core_id: usize,
    pub is_sampled: bool,
    pub session_id: Option<u64>,
}

/// The HTTP request a plugin returned.
#[derive(Debug, Clone, Serialize)]
pub struct PluginHttpRequestSpec {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl PluginHttpRequestSpec {
    /// Convert to the real HttpRequestSpec type. Methods are case-insensitive;
    /// custom ones are allowed as long as they are valid HTTP tokens.
    pub fn into_http_request_spec(self) -> Result<netanvil_types::HttpRequestSpec> {
        let method = self.method.to_uppercase().parse().map_err(|_| {
            PluginError::InvalidResponse(format!("invalid HTTP method '{}'", self.method))
        })?;
        if !has_http_scheme(&self.url) {
            return Err(PluginError::InvalidResponse(format!(
                "'url' has to begin with http:// or https://, got '{}'",
                self.url
            )));
        }
        Ok(netanvil_types::HttpRequestSpec {
            method,
            url: self.url,
            headers: self.headers,
            body: self.body.map(Into::into),
            ..Default::default()
        })
    }
}

/// Whether a URL says that it is one for HTTP. A look at its beginning: the
/// client parses it, and remembers the result.
pub(crate) fn has_http_scheme(url: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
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
/// (script function or WASM export). When absent but `on_response`
/// exists, defaults to `headers: true, body: false`.
///
/// This controls both what the executor captures AND what gets serialized
/// to the plugin boundary, avoiding work for data the plugin won't use.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResponseConfig {
    /// Whether to include response headers in the on_response callback.
    pub headers: bool,
    /// Whether to include response body in the on_response callback, and how.
    pub body: BodyForm,
}

/// What a plugin gets as the body of a response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BodyForm {
    #[default]
    None,
    /// A string, in which U+FFFD replaces whatever is not UTF-8.
    Text,
    /// Exactly the bytes that arrived.
    Bytes,
}

impl ResponseConfig {
    /// Default when on_response exists but response_config doesn't:
    /// headers enabled (most common need), body disabled (expensive).
    pub fn on_response_default() -> Self {
        Self {
            headers: true,
            body: BodyForm::None,
        }
    }

    /// Read what the `response_config()` of a script returned.
    ///
    /// `body` can be a boolean or `"bytes"`. That makes a difference where
    /// strings are text, which `strings_are_bytes` tells.
    pub fn read(
        fields: &mut impl OutputFields,
        protocol: Protocol,
        strings_are_bytes: bool,
    ) -> Result<Self> {
        let headers = fields.boolean("headers")?.unwrap_or(false);
        // First as a string: a boolean is never one.
        let is_wanted = match fields.string("body") {
            Ok(Some(form)) if form == "bytes" => None,
            Ok(Some(_)) => return Err(wrong_type("body", "a boolean or \"bytes\"")),
            Ok(None) => Some(false),
            Err(_) => Some(fields.boolean("body")?.unwrap_or(false)),
        };
        let body = match is_wanted {
            Some(false) => BodyForm::None,
            Some(true) if !strings_are_bytes => BodyForm::Text,
            _ => BodyForm::Bytes,
        };
        if protocol == Protocol::Dns && body == BodyForm::Text {
            return Err(PluginError::InvalidResponse(
                "a DNS response is not text: response_config() has to ask for a 'body' of \"bytes\""
                    .into(),
            ));
        }
        fields.finish()?;
        Ok(Self { headers, body })
    }
}

/// Response headers for a script, whose table has room for one value per name.
///
/// The values of a header that came several times become one string, with a
/// comma between them, as RFC 9110 (5.3) allows. Only cookies may not be joined
/// like that, because commas are a part of them. They get a line break, which
/// no value contains, so that a script can tell them apart.
pub fn one_value_per_name(headers: &[(String, String)]) -> Cow<'_, [(String, String)]> {
    // The values of one name follow each other. Most responses have only one.
    let same_name = |a: &(String, String), b: &(String, String)| a.0 == b.0;
    if !headers.windows(2).any(|two| same_name(&two[0], &two[1])) {
        return headers.into();
    }
    let join = |same: &[(String, String)]| {
        let name = same[0].0.clone();
        let values: Vec<&str> = same.iter().map(|(_, value)| value.as_str()).collect();
        let separator = if name == "set-cookie" { "\n" } else { ", " };
        (name, values.join(separator))
    };
    headers.chunk_by(same_name).map(join).collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn headers<const N: usize>(pairs: [(&str, &str); N]) -> Vec<(String, String)> {
        let owned = |(name, value): (&str, &str)| (name.to_string(), value.to_string());
        pairs.map(owned).to_vec()
    }

    #[test]
    fn repeated_headers_become_one() {
        let joined = one_value_per_name(&headers([
            ("via", "a"),
            ("set-cookie", "x=1; path=/"),
            ("set-cookie", "y=1, 2"),
            ("set-cookie", "x=3"),
            ("vary", "origin"),
            ("vary", "accept, cookie"),
        ]))
        .into_owned();
        let expected = headers([
            ("via", "a"),
            ("set-cookie", "x=1; path=/\ny=1, 2\nx=3"),
            ("vary", "origin, accept, cookie"),
        ]);
        assert_eq!(joined, expected);
    }

    /// Scripts get the headers of every response.
    #[test]
    fn nothing_is_copied_without_repeated_headers() {
        for headers in [
            headers([]),
            headers([("via", "a")]),
            headers([("via", "a"), ("vary", "a"), ("set-cookie", "a")]),
        ] {
            let same = one_value_per_name(&headers);
            assert!(matches!(same, Cow::Borrowed(same) if same == headers));
        }
    }
}
