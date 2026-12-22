use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Protocol-generic spec bound
// ---------------------------------------------------------------------------

/// Marker trait for protocol-specific request specifications.
///
/// Every protocol (HTTP, gRPC, raw TCP, etc.) defines its own spec type
/// that implements this trait. The pipeline traits (`RequestGenerator`,
/// `RequestTransformer`, `RequestExecutor`) are generic over any
/// `ProtocolSpec` via an associated type.
pub trait ProtocolSpec: std::fmt::Debug + Clone + 'static {}

impl ProtocolSpec for HttpRequestSpec {}

/// Context for a single request, created by the worker scheduling loop.
#[derive(Debug, Clone)]
pub struct RequestContext {
    /// Unique among the requests of one test on one node. The workers take
    /// turns (`sequence * workers + core_id`), so use `core_id` to tell them
    /// apart rather than deriving it from this.
    pub request_id: u64,
    /// When this request SHOULD have been sent (for coordinated omission tracking)
    pub intended_time: Instant,
    /// When the timer thread dispatched the request to the I/O worker.
    pub sent_time: Instant,
    /// When the I/O worker took the request from its channel.
    pub actual_time: Instant,
    /// When the request task started executing. Everything before this point is
    /// client-side delay. During `generate` and `transform`, which run earlier,
    /// this equals `actual_time`.
    pub dispatch_time: Instant,
    /// Which core is executing this request
    pub core_id: usize,
    /// Whether this request is selected for detailed sampling
    pub is_sampled: bool,
    /// Session ID, if session simulation is active
    pub session_id: Option<u64>,
}

/// What to send. Produced by RequestGenerator, modified by RequestTransformer.
/// HTTP-specific: carries method, URL, headers, and optional body.
#[derive(Debug, Clone)]
pub struct HttpRequestSpec {
    pub method: http::Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// What happened. Produced by RequestExecutor, consumed by MetricsCollector.
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    pub request_id: u64,
    pub intended_time: Instant,
    pub sent_time: Instant,
    pub actual_time: Instant,
    pub dispatch_time: Instant,
    pub timing: TimingBreakdown,
    pub status: Option<u16>,
    /// Bytes sent to the target (request payload size).
    pub bytes_sent: u64,
    /// Bytes received from the target (response payload size).
    pub response_size: u64,
    pub error: Option<ExecutionError>,
    /// Response headers, populated when capture_headers is enabled on the executor.
    /// Each entry is (header_name, header_value).
    pub response_headers: Option<Vec<(String, String)>>,
    /// Response body bytes, populated when capture_body is enabled on the executor.
    /// Only captured for a configurable percentage of requests.
    /// Uses `bytes::Bytes` for zero-copy sharing (reference-counted, no memcpy).
    pub response_body: Option<bytes::Bytes>,
}

/// Latency breakdown for a single request.
#[derive(Debug, Clone, Default)]
pub struct TimingBreakdown {
    pub dns_lookup: Duration,
    pub tcp_connect: Duration,
    pub tls_handshake: Duration,
    pub time_to_first_byte: Duration,
    pub content_transfer: Duration,
    /// Service time: from the start of execution to completion.
    pub total: Duration,
}

/// Errors that can occur during request execution.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ExecutionError {
    #[error("connection failed: {0}")]
    Connect(String),

    #[error("request timed out")]
    Timeout,

    #[error("HTTP error: {0}")]
    Http(String),

    #[error("TLS error: {0}")]
    Tls(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("{0}")]
    Other(String),
}
