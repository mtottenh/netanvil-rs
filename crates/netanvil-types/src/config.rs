use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::distribution::{CountDistribution, ValueDistribution};
use crate::dns_spec::DnsQueryType;
use crate::tcp_spec::{TcpFraming, TcpTestMode};

fn default_true() -> bool {
    true
}

/// Top-level test configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestConfig {
    /// Target URL(s)
    pub targets: Vec<String>,
    /// HTTP method
    pub method: String,
    /// Test duration
    pub duration: Duration,
    /// Rate configuration
    pub rate: RateConfig,
    /// Scheduler type
    pub scheduler: SchedulerConfig,
    /// Headers to add to every request
    pub headers: Vec<(String, String)>,
    /// Number of worker cores (0 = auto-detect)
    pub num_cores: usize,
    /// Connection settings
    pub connections: ConnectionConfig,
    /// How often the coordinator runs its control loop.
    /// Minimum 1 second. Default 3 seconds.
    /// `metrics_interval` is derived internally as `control_interval / 2`.
    pub control_interval: Duration,
    /// HTTP status codes >= this threshold count as errors in metrics.
    /// Set to 0 to disable HTTP error classification (only transport errors count).
    /// Default: 400 (all 4xx and 5xx are errors).
    pub error_status_threshold: u16,
    /// Optional URL to poll for external metrics (JSON object).
    /// Used with PID `TargetMetric::External` to control rate based on
    /// server-reported metrics (e.g. proxy load, queue depth).
    pub external_metrics_url: Option<String>,
    /// JSON field name to extract from the external metrics response.
    /// E.g. "load" extracts the numeric value from `{"load": 82.5}`.
    pub external_metrics_field: Option<String>,
    /// Optional bandwidth limit in bits per second for modem speed simulation.
    /// When set, the HTTP executor throttles TCP reads to this rate and tunes
    /// per-socket receive buffers to create real TCP-level backpressure.
    /// Example values: 56_000 (56kbps modem), 1_000_000 (1 Mbps), 10_000_000 (10 Mbps).
    #[serde(default)]
    pub bandwidth_limit_bps: Option<u64>,
    /// Warmup duration excluded from metrics. Workers run normally during
    /// warmup (connections establish, caches warm) but the coordinator
    /// discards all metrics until the warmup period ends.
    #[serde(default)]
    pub warmup_duration: Option<Duration>,
    /// Stop after this many total requests (across all cores).
    #[serde(default)]
    pub max_requests: Option<u64>,
    /// Stop if cumulative error count exceeds this threshold.
    #[serde(default)]
    pub autostop_threshold: Option<u64>,
    /// Stop if cumulative refused/failed connection count exceeds this threshold.
    #[serde(default)]
    pub refusestop_threshold: Option<u64>,
    /// Whether to wait for in-flight requests on shutdown. Default: true.
    #[serde(default = "default_true")]
    pub graceful_shutdown: bool,
    /// Optional plugin configuration for custom request generation.
    /// When set, the test uses the plugin's generator instead of the default
    /// `SimpleGenerator`. In distributed mode, the leader embeds the plugin
    /// source (script text or WASM bytes) so agents can instantiate generators.
    #[serde(default)]
    pub plugin: Option<PluginConfig>,
    /// Options for TCP/UDP/DNS/Redis tests. `None` means HTTP.
    /// Serializable for transmission from leader to agent nodes.
    #[serde(default)]
    pub protocol: Option<ProtocolConfig>,
    /// HTTP version selection for load traffic.
    /// Controls ALPN negotiation and hyper client HTTP/2 settings.
    #[serde(default)]
    pub http_version: HttpVersion,
    /// TLS configuration for load traffic connections to the target.
    /// When set, all HTTPS connections use the specified client certs,
    /// verification settings, SNI, and cipher preferences.
    #[serde(default)]
    pub tls_client: Option<TlsClientConfig>,
    /// Stop when cumulative bytes received reaches this threshold.
    #[serde(default)]
    pub target_bytes: Option<u64>,
    /// Response headers to track value distributions for.
    /// Each header name listed here will have its response values counted
    /// per-core and aggregated (e.g., `["X-Cache"]` for cache-hit tracking).
    #[serde(default)]
    pub tracked_response_headers: Vec<String>,
    /// Enable MD5 body verification. When true, the metrics collector
    /// computes MD5 of response bodies and compares with the Content-MD5
    /// header. Mismatches are counted in MetricsSnapshot::md5_mismatches.
    #[serde(default)]
    pub md5_check_enabled: bool,
    /// Response headers to extract as numeric PID signals.
    /// Each configured header is parsed as f64 per-request, aggregated
    /// per metrics window, and injected into `MetricsSummary::external_signals`
    /// for use with `TargetMetric::External { name }`.
    #[serde(default)]
    pub response_signal_headers: Vec<ResponseSignalConfig>,
    /// Per-request event log configuration.
    /// When set, each I/O worker core writes an Arrow IPC file with one row
    /// per completed request (timing, status, bytes, errors).
    #[serde(default)]
    pub event_log: Option<EventLogOutput>,
    /// Fraction of TCP reads to sample for CPU affinity observation (0.0-1.0).
    /// When > 0.0, uses io_uring linked SQEs to atomically read SO_INCOMING_CPU.
    /// Default: 0.0 (disabled).
    #[serde(default)]
    pub health_sample_rate: f64,
    /// Path for control-plane trace recording. When set, records per-tick
    /// controller decisions to a structured file for post-test analysis.
    /// Extension determines format: `.jsonl` (default), `.arrow` (future).
    #[serde(default)]
    pub control_trace: Option<String>,
}

/// Per-request event log output configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventLogOutput {
    /// Directory path for per-core Arrow IPC files.
    /// Created automatically if it doesn't exist.
    pub output_dir: String,
    /// Fraction of requests to log (0.0-1.0). Default: 1.0 (log all).
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f64,
}

fn default_sample_rate() -> f64 {
    1.0
}

/// Protocol-specific configuration for non-HTTP tests.
///
/// Every option is typed: unknown modes, framings, query types and malformed
/// hex are rejected while deserializing. The JSON form uses the same strings
/// as the command line, tagged by `type`:
/// `{"type": "Tcp", "mode": "rr", "payload_hex": "00ff", "framing": "raw", ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ProtocolConfig {
    Tcp(TcpProtocolConfig),
    Udp(UdpProtocolConfig),
    Dns(DnsProtocolConfig),
    Redis(RedisProtocolConfig),
}

impl ProtocolConfig {
    pub fn kind(&self) -> Protocol {
        match self {
            Self::Tcp(_) => Protocol::Tcp,
            Self::Udp(_) => Protocol::Udp,
            Self::Dns(_) => Protocol::Dns,
            Self::Redis(_) => Protocol::Redis,
        }
    }
}

/// TCP test options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TcpProtocolConfig {
    pub mode: TcpTestMode,
    /// Payload bytes. Hex-encoded as `payload_hex` in JSON.
    #[serde(rename = "payload_hex", with = "crate::parse::hex_string")]
    pub payload: Vec<u8>,
    pub framing: TcpFraming,
    /// Request size distribution for the modes with a protocol header.
    pub request_size: ValueDistribution<u16>,
    /// Response size distribution for RR/CRR/SOURCE/BIDIR modes.
    pub response_size: ValueDistribution<u32>,
    /// Whether echo mode waits for a response after sending.
    #[serde(default = "default_true")]
    pub expect_response: bool,
    /// Server-side latency injection in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_us: Option<u32>,
    /// Server-side error injection rate per 10,000 requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_rate: Option<u32>,
}

impl Default for TcpProtocolConfig {
    fn default() -> Self {
        Self {
            mode: TcpTestMode::Echo,
            payload: Vec::new(),
            framing: TcpFraming::Raw,
            request_size: ValueDistribution::Fixed(0),
            response_size: ValueDistribution::Fixed(0),
            expect_response: true,
            latency_us: None,
            error_rate: None,
        }
    }
}

/// UDP test options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UdpProtocolConfig {
    /// Payload bytes. Hex-encoded as `payload_hex` in JSON.
    #[serde(rename = "payload_hex", with = "crate::parse::hex_string")]
    pub payload: Vec<u8>,
    /// Whether to wait for a response datagram.
    pub expect_response: bool,
}

impl Default for UdpProtocolConfig {
    fn default() -> Self {
        Self {
            payload: Vec::new(),
            expect_response: true,
        }
    }
}

/// DNS test options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DnsProtocolConfig {
    /// Domain names to query. One comma-separated string in JSON; an array is
    /// accepted too.
    #[serde(with = "crate::parse::comma_separated")]
    pub domains: Vec<String>,
    pub query_type: DnsQueryType,
    /// Whether to set the RD (recursion desired) flag.
    pub recursion: bool,
}

impl Default for DnsProtocolConfig {
    fn default() -> Self {
        Self {
            domains: Vec::new(),
            query_type: DnsQueryType::A,
            recursion: true,
        }
    }
}

/// Redis test options. The password is left out of the `Debug` output, which
/// ends up in logs.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RedisProtocolConfig {
    /// Optional AUTH password.
    pub password: Option<String>,
    /// Database number (SELECT).
    pub db: Option<u16>,
    /// Command sent when no plugin is configured.
    pub command: String,
    /// Arguments sent when no plugin is configured.
    pub args: Vec<String>,
}

impl std::fmt::Debug for RedisProtocolConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            password,
            db,
            command,
            args,
        } = self;
        f.debug_struct("RedisProtocolConfig")
            .field("password", &password.as_ref().map(|_| "[redacted]"))
            .field("db", db)
            .field("command", command)
            .field("args", args)
            .finish()
    }
}

impl Default for RedisProtocolConfig {
    fn default() -> Self {
        Self {
            password: None,
            db: None,
            command: "PING".into(),
            args: Vec::new(),
        }
    }
}

/// The protocol a test speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Http,
    Tcp,
    Udp,
    Dns,
    Redis,
}

impl Protocol {
    /// Lowercase name, which is also the URL scheme for socket protocols.
    pub fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Dns => "dns",
            Self::Redis => "redis",
        }
    }

    /// The protocol implied by a target's scheme. Anything without one of the
    /// socket schemes is treated as HTTP and left for validation to judge.
    pub fn from_target(target: &str) -> Self {
        [Self::Tcp, Self::Udp, Self::Dns, Self::Redis]
            .into_iter()
            .find(|p| {
                target
                    .strip_prefix(p.name())
                    .is_some_and(|rest| rest.starts_with("://"))
            })
            .unwrap_or(Self::Http)
    }
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Plugin configuration embedded in TestConfig.
///
/// Carries the plugin type and source code/binary so it can be serialized
/// over the wire from leader to agent nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Which plugin runtime to use.
    pub plugin_type: PluginType,
    /// Plugin source: script text (for Lua/hybrid) or WASM binary bytes.
    pub source: Vec<u8>,
}

/// Available plugin runtime types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginType {
    /// Lua config script → native Rust hot path. Zero per-request overhead.
    Hybrid,
    /// LuaJIT per-request generator. ~2μs per call.
    Lua,
    /// WASM module per-request generator. ~2.7μs per call.
    Wasm,
    /// V8 JavaScript per-request generator. Requires the `v8` feature flag.
    Js,
}

/// HTTP version to use for load traffic connections.
///
/// Controls ALPN negotiation and hyper client configuration. This is a
/// transport-level setting — plugins produce version-agnostic `HttpRequestSpec`
/// and the executor handles version negotiation transparently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HttpVersion {
    /// HTTP/1.1 only. ALPN: ["http/1.1"]. Default behavior.
    #[default]
    Http1,
    /// HTTP/2 only (TLS). ALPN: ["h2"]. Fails if server doesn't support h2.
    Http2,
    /// HTTP/2 cleartext (h2c). No TLS. Uses HTTP/2 prior knowledge.
    Http2c,
    /// Let ALPN negotiate. ALPN: ["h2", "http/1.1"].
    Auto,
}

impl TestConfig {
    /// The protocol this configuration runs, as declared by `protocol`.
    pub fn protocol_kind(&self) -> Protocol {
        self.protocol
            .as_ref()
            .map_or(Protocol::Http, ProtocolConfig::kind)
    }

    /// Get the initial RPS from the rate config.
    pub fn initial_rps(&self) -> f64 {
        match &self.rate {
            RateConfig::Static { rps } => *rps,
            RateConfig::Step { steps } => steps.first().map(|(_, rps)| *rps).unwrap_or(100.0),
            RateConfig::Adaptive {
                warmup,
                initial_rps,
                bounds,
                ..
            } => initial_rps
                .unwrap_or_else(|| warmup.as_ref().map(|w| w.rps).unwrap_or(bounds.min_rps)),
        }
    }
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            targets: vec!["http://localhost:8080".to_string()],
            method: "GET".to_string(),
            duration: Duration::from_secs(10),
            rate: RateConfig::Static { rps: 100.0 },
            scheduler: SchedulerConfig::default(),
            headers: Vec::new(),
            num_cores: 0,
            connections: ConnectionConfig::default(),
            control_interval: Duration::from_secs(3),
            error_status_threshold: 400,
            external_metrics_url: None,
            external_metrics_field: None,
            bandwidth_limit_bps: None,
            warmup_duration: None,
            max_requests: None,
            autostop_threshold: None,
            refusestop_threshold: None,
            graceful_shutdown: true,
            plugin: None,
            protocol: None,
            http_version: HttpVersion::default(),
            tls_client: None,
            target_bytes: None,
            tracked_response_headers: Vec::new(),
            md5_check_enabled: false,
            response_signal_headers: Vec::new(),
            event_log: None,
            health_sample_rate: 0.0,
            control_trace: None,
        }
    }
}

/// Which scheduling discipline to use for request timing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum SchedulerConfig {
    /// Fixed intervals: exactly 1/rate between each request.
    #[default]
    ConstantRate,
    /// Poisson process: exponentially distributed inter-arrival times.
    /// Models realistic independent user arrivals.
    Poisson {
        /// Optional seed for deterministic replay.
        seed: Option<u64>,
    },
}

/// How request rate is controlled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RateConfig {
    /// Constant request rate.
    Static { rps: f64 },
    /// Rate changes at specified time offsets. Vec of (offset_from_start, rps).
    Step { steps: Vec<(Duration, f64)> },
    /// Unified adaptive controller: feedback-based rate control with
    /// composable constraints (threshold and/or PID setpoint tracking).
    Adaptive {
        bounds: BoundsConfig,
        #[serde(default)]
        warmup: Option<WarmupConfig>,
        /// Starting rate when no warmup is configured. Defaults to bounds.min_rps.
        #[serde(default)]
        initial_rps: Option<f64>,
        constraints: Vec<ConstraintConfig>,
        /// How rate increases when no constraints object.
        #[serde(default)]
        increase: Option<IncreasePolicyConfig>,
        /// Post-backoff increase suppression.
        #[serde(default)]
        cooldown: Option<CooldownPolicyConfig>,
        /// Known-good rate floor (prevents deep drops on transient spikes).
        #[serde(default)]
        floor: Option<FloorPolicyConfig>,
        /// Per-tick rate-of-change limits (asymmetric: increases bounded
        /// more tightly than decreases).
        #[serde(default)]
        rate_change_limits: Option<RateChangeLimitsConfig>,
    },
}

/// Which metric the PID controller targets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TargetMetric {
    LatencyP50,
    LatencyP90,
    LatencyP99,
    ErrorRate,
    /// Send throughput in Mbps. PID increases rate when below target.
    ThroughputSend,
    /// Receive throughput in Mbps. PID increases rate when below target.
    ThroughputRecv,
    /// Server-reported metric, identified by name.
    /// The coordinator polls an external endpoint and injects the value
    /// into MetricsSummary::external_signals.
    External {
        name: String,
    },
}

/// Connection pool and timeout settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionConfig {
    /// Maximum concurrent connections per core and target. Requests beyond it
    /// wait for a connection, and the wait is part of their latency.
    /// `Some(0)` = unlimited. By default HTTP is not limited, so that a slow
    /// target cannot hold back the load; TCP is limited to 100.
    #[serde(default)]
    pub max_connections_per_core: Option<usize>,
    /// Limit on opening an HTTP connection: name resolution, TCP connect and
    /// TLS handshake together. The request timeout applies as well.
    pub connect_timeout: Duration,
    /// Per-request timeout
    pub request_timeout: Duration,
    /// Connection lifecycle policy
    pub connection_policy: ConnectionPolicy,
    /// Which addresses of an HTTP target to connect to, and in which order.
    /// When unset, all of them, in the order of the resolver.
    #[serde(default)]
    pub dns_mode: Option<DnsMode>,
    /// Maximum concurrent in-flight requests per I/O core. When at capacity,
    /// new fire events are dropped (not queued), creating visible backpressure.
    /// 0 = auto-compute from max_rps, cores, and latency budget.
    #[serde(default)]
    pub max_in_flight_per_core: usize,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            max_connections_per_core: None,
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(30),
            connection_policy: ConnectionPolicy::KeepAlive,
            dns_mode: None,
            max_in_flight_per_core: 0, // auto
        }
    }
}

/// DNS resolution preference for target hostname lookup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DnsMode {
    /// IPv4 only (A records).
    V4,
    /// IPv6 only (AAAA records).
    V6,
    /// Prefer IPv4, fall back to IPv6.
    PreferV4,
    /// Prefer IPv6, fall back to IPv4.
    PreferV6,
}

impl std::str::FromStr for DnsMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "v4" => Ok(Self::V4),
            "v6" => Ok(Self::V6),
            "prefer-v4" => Ok(Self::PreferV4),
            "prefer-v6" => Ok(Self::PreferV6),
            _ => Err(format!(
                "unknown DNS mode '{s}': expected v4, v6, prefer-v4 or prefer-v6"
            )),
        }
    }
}

/// How connections to the target are managed.
///
/// Connections are closed by sending `Connection: close` with a request. Over
/// HTTP/2, which has no such header, the client closes the connection itself
/// once the response is complete.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConnectionPolicy {
    /// Always reuse connections via HTTP keep-alive.
    /// This is the default and matches standard HTTP/1.1 behavior.
    KeepAlive,

    /// Close the connection after every request.
    /// Forces a new TCP connection (+ TLS handshake) for each request.
    /// Useful for testing connection establishment rate.
    AlwaysNew,

    /// Open a new connection for every request but don't close old ones.
    /// Old connections are intentionally leaked (fd stays open) so the
    /// server sees idle persistent connections accumulating.
    /// Does NOT send `Connection: close` — connections appear keep-alive.
    /// Useful for stress-testing server idle connection handling.
    /// Users need high ulimits (each request opens a new fd).
    NoReuse,

    /// Mixed behavior simulating realistic client populations.
    /// A configurable fraction of requests reuse connections; the
    /// remainder force new connections.
    Mixed {
        /// Fraction of requests that reuse existing connections (0.0-1.0).
        /// The remainder send `Connection: close`.
        persistent_ratio: f64,
        /// Connection lifetime in number of requests. When set, each
        /// simulated connection closes after this many requests and a
        /// new one is opened. The count is sampled from the distribution
        /// each time a connection is "opened".
        /// None = unlimited (close only based on persistent_ratio).
        connection_lifetime: Option<CountDistribution>,
    },
}

// `CountDistribution` (= `ValueDistribution<u32>`) is defined in
// `crate::distribution` and re-exported from `crate::lib`.

/// TLS configuration for HTTP executor connections to the target.
///
/// Controls client certificates, server verification, SNI, and cipher
/// selection for load traffic connections. Separate from [`TlsConfig`]
/// (which is for leader↔agent mTLS).
///
/// Certificates and keys are given as the path of a PEM file or as the PEM
/// text itself. The text travels with the test to agents; a path has to exist
/// on each of them.
#[derive(Clone, Serialize, Deserialize)]
pub struct TlsClientConfig {
    /// Client certificate (leaf + optional chain).
    #[serde(default)]
    pub client_cert: Option<String>,
    /// Client private key (PKCS#1, PKCS#8 or SEC1).
    #[serde(default)]
    pub client_key: Option<String>,
    /// CA certificate for server verification. When set with
    /// `verify_server: true`, only this CA is trusted.
    #[serde(default)]
    pub ca_cert: Option<String>,
    /// Whether to verify the server's certificate. Default: true.
    #[serde(default = "default_true")]
    pub verify_server: bool,
    /// Name to send as SNI and to expect in the server's certificate,
    /// instead of the host of the URL. The Host header is not affected.
    #[serde(default)]
    pub sni_override: Option<String>,
    /// OpenSSL-style cipher string. Filters rustls cipher suites to
    /// only those matching. Only modern AEAD suites are available;
    /// legacy ciphers (RC4, DES, CBC) will produce an error.
    #[serde(default)]
    pub cipher_list: Option<String>,
    /// Disable TLS session resumption. When true, every connection
    /// performs a full handshake (equivalent to legacy `-ctxreset 0`).
    #[serde(default)]
    pub disable_session_resumption: bool,
}

impl Default for TlsClientConfig {
    /// Verify servers against the system's trusted roots.
    fn default() -> Self {
        Self {
            client_cert: None,
            client_key: None,
            ca_cert: None,
            verify_server: true,
            sni_override: None,
            cipher_list: None,
            disable_session_resumption: false,
        }
    }
}

impl TlsClientConfig {
    /// Whether a certificate or key setting is PEM text rather than a path.
    pub fn is_inline_pem(source: &str) -> bool {
        source.contains("-----BEGIN ")
    }

    /// Replace the paths of certificates and keys by the contents of the
    /// files, so that the settings work on another machine.
    pub fn embed_files(&mut self) -> std::io::Result<()> {
        for source in [
            &mut self.client_cert,
            &mut self.client_key,
            &mut self.ca_cert,
        ] {
            let Some(source) = source else { continue };
            if !Self::is_inline_pem(source) {
                *source = std::fs::read_to_string(&*source).map_err(|e| {
                    std::io::Error::new(e.kind(), format!("cannot read '{source}': {e}"))
                })?;
            }
        }
        Ok(())
    }
}

/// Leaves out the private key.
impl std::fmt::Debug for TlsClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsClientConfig")
            .field("client_cert", &self.client_cert)
            .field("client_key", &self.client_key.as_ref().map(|_| "[hidden]"))
            .field("ca_cert", &self.ca_cert)
            .field("verify_server", &self.verify_server)
            .field("sni_override", &self.sni_override)
            .field("cipher_list", &self.cipher_list)
            .field(
                "disable_session_resumption",
                &self.disable_session_resumption,
            )
            .finish()
    }
}

/// Configuration for extracting a numeric signal from response headers.
///
/// The value is parsed as f64 per-request and aggregated per metrics window.
/// The aggregated value is injected into `MetricsSummary::external_signals`
/// and can be targeted by `TargetMetric::External { name }` for PID control.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseSignalConfig {
    /// Response header name to extract (case-insensitive match).
    pub header: String,
    /// Signal name as it appears in `MetricsSummary::external_signals`.
    /// Defaults to the header name if not set.
    #[serde(default)]
    pub signal_name: Option<String>,
    /// How to aggregate per-request values across a metrics window.
    #[serde(default)]
    pub aggregation: SignalAggregation,
}

impl ResponseSignalConfig {
    /// The signal name used in MetricsSummary::external_signals.
    pub fn signal_name(&self) -> &str {
        self.signal_name.as_deref().unwrap_or(&self.header)
    }
}

/// How to aggregate per-request numeric values across a metrics window.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub enum SignalAggregation {
    /// Arithmetic mean of all values in the window.
    #[default]
    Mean,
    /// Maximum value in the window.
    Max,
    /// Most recent value seen in the window.
    Last,
}

// ---------------------------------------------------------------------------
// External signal constraints (for ramp controller)
// ---------------------------------------------------------------------------

/// Configuration for an external signal constraint in the ramp controller.
///
/// Maps a named signal from `MetricsSummary::external_signals` to a
/// backoff constraint. The ramp controller backs off when the signal
/// exceeds (or falls below, depending on `direction`) the threshold.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalConstraintConfig {
    /// Signal name matching a key in `MetricsSummary::external_signals`.
    pub signal_name: String,
    /// Threshold at which severity = 1.0 (violation begins).
    pub threshold: f64,
    /// Whether higher or lower signal values indicate worse conditions.
    #[serde(default)]
    pub direction: SignalDirection,
    /// What to do when the signal is absent or stale.
    #[serde(default)]
    pub on_missing: MissingSignalBehavior,
    /// Number of ticks without a signal update before it's considered stale.
    #[serde(default = "default_stale_ticks")]
    pub stale_after_ticks: u32,
    /// Consecutive ticks of violation required before triggering backoff.
    /// Higher values filter noise at the cost of slower response.
    #[serde(default = "default_constraint_persistence")]
    pub persistence: u32,
}

fn default_stale_ticks() -> u32 {
    3
}

fn default_constraint_persistence() -> u32 {
    1
}

/// Whether higher or lower signal values indicate worse conditions.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum SignalDirection {
    /// Higher values are worse (e.g., drop_rate, cpu_pct, queue_depth).
    /// Severity = value / threshold.
    #[default]
    HigherIsWorse,
    /// Lower values are worse (e.g., free_fds, available_memory).
    /// Severity = threshold / value.
    LowerIsWorse,
}

/// Behavior when an expected signal is not present in `MetricsSummary`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum MissingSignalBehavior {
    /// Act as if the constraint doesn't exist (no restriction).
    #[default]
    Ignore,
    /// Suppress rate increases but don't back off.
    Hold,
    /// Treat as worst-case violation (hard backoff).
    Backoff,
}

// ---------------------------------------------------------------------------
// Adaptive controller config types (Step 1 of API rationalization)
// ---------------------------------------------------------------------------

fn default_persistence() -> u32 {
    1
}

fn default_tracking_gain() -> f64 {
    0.5
}

fn default_autotune_duration() -> Duration {
    Duration::from_secs(3)
}

fn default_smoothing() -> f64 {
    0.3
}

/// Reference to a metric source — either a built-in internal metric or an
/// external signal endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetricRef {
    Internal(InternalMetric),
    External(ExternalMetricRef),
}

/// Built-in metrics available from the metrics collector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InternalMetric {
    LatencyP50,
    LatencyP90,
    LatencyP99,
    ErrorRate,
    ThroughputSend,
    ThroughputRecv,
    TimeoutFraction,
    InFlightDropFraction,
}

/// Reference to an external metric signal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalMetricRef {
    pub name: String,
    #[serde(default)]
    pub direction: SignalDirection,
    #[serde(default = "default_stale_ticks")]
    pub stale_after_ticks: u32,
    #[serde(default)]
    pub on_missing: MissingSignalBehavior,
}

/// A single constraint in the Adaptive rate controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ConstraintConfig {
    Threshold(ThresholdConstraintConfig),
    Setpoint(SetpointConstraintConfig),
}

/// Configuration for a threshold-based (AIMD) constraint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThresholdConstraintConfig {
    pub id: String,
    pub metric: MetricRef,
    #[serde(default)]
    pub smoother: Option<SmootherConfig>,
    /// Override the default constraint class. Defaults: TimeoutFraction and
    /// InFlightDropFraction -> Catastrophic; everything else -> OperatingPoint.
    /// Most users should leave this unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_override: Option<ConstraintClassConfig>,
    #[serde(flatten)]
    pub threshold_source: ThresholdSource,
    #[serde(default = "default_persistence")]
    pub persistence: u32,
    #[serde(default)]
    pub self_caused_cap: Option<f64>,
    #[serde(default)]
    pub backoff: Option<BackoffConfig>,
}

/// How the threshold value is determined.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ThresholdSource {
    Absolute {
        threshold: f64,
    },
    FromBaseline {
        threshold_from_baseline: BaselineMultiplier,
    },
}

/// Multiplier applied to the warmup baseline to derive a threshold.
///
/// The effective baseline used is `max(observed_baseline, baseline_floor_ms)`,
/// which prevents sub-millisecond services from getting thresholds too tight
/// to absorb normal OS scheduling jitter (timer ticks, softirq deferral, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineMultiplier {
    pub multiplier: f64,
    /// Floor applied to the observed baseline before multiplying.
    /// Default: 4.0ms — on a 100Hz tick kernel the p99 jitter envelope
    /// reaches 4-5ms due to ksoftirqd scheduling deferral (up to one
    /// 10ms tick) and softirq budget exhaustion. A 4ms floor with a
    /// typical 1.2x multiplier gives a 4.8ms threshold, just above the
    /// observed jitter ceiling while still detecting genuine saturation.
    #[serde(default = "default_baseline_floor_ms")]
    pub baseline_floor_ms: f64,
}

fn default_baseline_floor_ms() -> f64 {
    4.0
}

/// Configuration for a setpoint-tracking (PID) constraint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetpointConstraintConfig {
    pub id: String,
    pub metric: MetricRef,
    #[serde(default)]
    pub smoother: Option<SmootherConfig>,
    pub target: f64,
    #[serde(default)]
    pub gains: GainsConfig,
    #[serde(default = "default_tracking_gain")]
    pub tracking_gain: f64,
}

/// How PID gains are determined for a setpoint constraint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GainsConfig {
    Auto {
        #[serde(default = "default_autotune_duration")]
        autotune_duration: Duration,
        #[serde(default = "default_smoothing")]
        smoothing: f64,
    },
    Manual {
        kp: f64,
        ki: f64,
        kd: f64,
    },
}

impl Default for GainsConfig {
    fn default() -> Self {
        GainsConfig::Auto {
            autotune_duration: default_autotune_duration(),
            smoothing: default_smoothing(),
        }
    }
}

/// Rate bounds for the Adaptive controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoundsConfig {
    pub min_rps: f64,
    pub max_rps: f64,
}

/// Warmup phase configuration for the Adaptive controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmupConfig {
    pub rps: f64,
    pub duration: Duration,
}

/// Signal smoother configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SmootherConfig {
    None,
    Ema { alpha: f64 },
    Median { size: usize },
}

/// Backoff factor overrides for threshold constraints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackoffConfig {
    #[serde(default = "default_gentle")]
    pub gentle: f64,
    #[serde(default = "default_moderate")]
    pub moderate: f64,
    #[serde(default = "default_hard")]
    pub hard: f64,
}

fn default_gentle() -> f64 {
    0.90
}
fn default_moderate() -> f64 {
    0.75
}
fn default_hard() -> f64 {
    0.50
}

/// Constraint class override for threshold constraints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConstraintClassConfig {
    OperatingPoint,
    Catastrophic,
}

// ---------------------------------------------------------------------------
// Controller-level policy configs (optional fields on Adaptive)
// ---------------------------------------------------------------------------

/// Congestion avoidance settings for the increase policy.
///
/// Near the last known failure rate, the controller switches from
/// multiplicative increase to additive increase (like TCP's congestion
/// avoidance phase). These parameters control that transition.
///
/// Omit or set to `null` in JSON to disable congestion avoidance entirely
/// (the controller will always use multiplicative increase).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CongestionAvoidanceConfig {
    /// Switch from multiplicative to additive increase when `current_rate`
    /// exceeds this fraction of the last failure rate. Default: 0.85.
    #[serde(default = "default_ca_trigger_threshold")]
    pub trigger_threshold: f64,
    /// Additive increase = `failure_rate × this`. Default: 0.01.
    #[serde(default = "default_ca_additive_fraction")]
    pub additive_fraction: f64,
    /// EMA smoothing on the failure-rate estimate. Default: 0.3.
    #[serde(default = "default_ca_failure_rate_alpha")]
    pub failure_rate_alpha: f64,
}

fn default_ca_trigger_threshold() -> f64 {
    0.85
}
fn default_ca_additive_fraction() -> f64 {
    0.01
}
fn default_ca_failure_rate_alpha() -> f64 {
    0.3
}

/// How rate increases when no constraints object.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum IncreasePolicyConfig {
    /// Rate grows by `factor` per clean tick (e.g., 1.10 = +10%/tick).
    /// Optionally, near a known failure rate, switches to additive increase
    /// when congestion avoidance is configured.
    Multiplicative {
        #[serde(default = "default_increase_factor")]
        factor: f64,
        /// Congestion avoidance settings. Omit or set to `null` to disable
        /// (always use multiplicative increase).
        #[serde(default)]
        congestion_avoidance: Option<CongestionAvoidanceConfig>,
    },
    /// Fixed increment per clean tick.
    Additive { increment: f64 },
}

impl Default for IncreasePolicyConfig {
    fn default() -> Self {
        Self::Multiplicative {
            factor: default_increase_factor(),
            congestion_avoidance: None,
        }
    }
}

fn default_increase_factor() -> f64 {
    1.10
}

/// Post-backoff increase suppression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CooldownPolicyConfig {
    /// Minimum cooldown ticks after a backoff.
    #[serde(default = "default_cooldown_min_ticks")]
    pub min_ticks: u32,
    /// Cooldown duration = recovery_estimate × this multiplier.
    #[serde(default = "default_cooldown_multiplier")]
    pub recovery_multiplier: f64,
}

impl Default for CooldownPolicyConfig {
    fn default() -> Self {
        Self {
            min_ticks: default_cooldown_min_ticks(),
            recovery_multiplier: default_cooldown_multiplier(),
        }
    }
}

fn default_cooldown_min_ticks() -> u32 {
    2
}
fn default_cooldown_multiplier() -> f64 {
    1.5
}

/// Known-good rate floor. Prevents deep rate drops on transient spikes.
/// Set to `None` (via `"floor": null`) to disable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FloorPolicyConfig {
    /// Floor = best_rate_in_window × fraction (e.g., 0.80 = 80%).
    #[serde(default = "default_floor_fraction")]
    pub fraction: f64,
    /// Window for geometric decay of the known-good rate.
    #[serde(default = "default_floor_window")]
    pub window: Duration,
}

impl Default for FloorPolicyConfig {
    fn default() -> Self {
        Self {
            fraction: default_floor_fraction(),
            window: default_floor_window(),
        }
    }
}

fn default_floor_fraction() -> f64 {
    0.80
}
fn default_floor_window() -> Duration {
    Duration::from_secs(60)
}

/// Per-tick rate-of-change limits. Asymmetric: increases are bounded
/// more tightly than decreases to prevent overshoot while allowing
/// aggressive backoff.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateChangeLimitsConfig {
    /// Maximum increase per tick as a fraction (e.g., 0.20 = +20%).
    #[serde(default = "default_max_increase")]
    pub max_increase_pct: f64,
    /// Maximum decrease per tick as a fraction (e.g., 0.50 = -50%).
    #[serde(default = "default_max_decrease")]
    pub max_decrease_pct: f64,
}

impl Default for RateChangeLimitsConfig {
    fn default() -> Self {
        Self {
            max_increase_pct: default_max_increase(),
            max_decrease_pct: default_max_decrease(),
        }
    }
}

fn default_max_increase() -> f64 {
    0.20
}
fn default_max_decrease() -> f64 {
    0.50
}

/// TLS configuration for mTLS between leader and agent nodes.
///
/// When provided, all leader↔agent communication uses mTLS:
/// - The server presents `cert`/`key` and verifies the client's cert against `ca_cert`
/// - The client presents `cert`/`key` and verifies the server's cert against `ca_cert`
///
/// All paths are to PEM-encoded files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsConfig {
    /// Path to the CA certificate PEM file (used to verify the peer).
    pub ca_cert: String,
    /// Path to this node's certificate PEM file.
    pub cert: String,
    /// Path to this node's private key PEM file.
    pub key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_modes() {
        for (text, expected) in [
            ("v4", "V4"),
            ("v6", "V6"),
            ("prefer-v4", "PreferV4"),
            ("prefer-v6", "PreferV6"),
        ] {
            assert_eq!(format!("{:?}", text.parse::<DnsMode>().unwrap()), expected);
        }
        assert!("v5".parse::<DnsMode>().is_err());
    }

    #[test]
    fn connection_limit_is_optional_in_json() {
        let mut json = serde_json::to_value(ConnectionConfig::default()).unwrap();
        let limit = |json: &serde_json::Value| {
            let config: ConnectionConfig = serde_json::from_value(json.clone()).unwrap();
            config.max_connections_per_core
        };
        assert_eq!(limit(&json), None);
        json["max_connections_per_core"] = 100.into();
        assert_eq!(limit(&json), Some(100));
        json.as_object_mut()
            .unwrap()
            .remove("max_connections_per_core");
        assert_eq!(limit(&json), None);
    }

    #[test]
    fn tls_settings_verify_by_default_and_hide_the_key() {
        let tls: TlsClientConfig = serde_json::from_str("{}").unwrap();
        assert!(tls.verify_server && TlsClientConfig::default().verify_server);
        let tls = TlsClientConfig {
            client_key: Some("-----BEGIN PRIVATE KEY-----\nsecret".into()),
            ..tls
        };
        assert!(!format!("{tls:?}").contains("secret"));
    }
}
