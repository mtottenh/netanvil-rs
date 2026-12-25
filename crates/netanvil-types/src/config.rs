use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};

use crate::criteria::Criterion;
use crate::distribution::{CountDistribution, ValueDistribution};
use crate::dns_spec::DnsQueryType;
use crate::kinds::{PluginType, Protocol};
use crate::parse::{self, format_duration, ParseError};
use crate::signal::MetricsSource;
use crate::target::has_credentials;
use crate::tcp_spec::{TcpFraming, TcpTestMode};

fn default_true() -> bool {
    true
}

/// The time that one "tick" stands for wherever a rate-control setting counts
/// ticks (`persistence`, `stale_after_ticks`, `min_ticks`, per-tick growth
/// factors and change limits, smoother windows).
///
/// It equals the default [`TestConfig::control_interval`]. The controller
/// converts these settings to time with it, so they mean the same whatever
/// interval the controller actually runs at.
pub const POLICY_TICK: Duration = Duration::from_secs(3);

/// Everything about a test: the JSON body of `POST /tests` on a leader daemon and
/// of `POST /test/start` on an agent, and what the command line is translated to.
/// See `docs/architecture.md`, "Test options".
///
/// In JSON, a field has the name of its option, and durations are text (`"60s"`,
/// `"5m"`). `targets`, `duration` and `rate` have to be given. All other fields have
/// the values of [`Default`] if they are missing.
///
/// A leader daemon stores it on disk, without its
/// [secrets](Self::withhold_secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestConfig {
    /// Target URL(s)
    pub targets: Vec<String>,
    /// Test duration
    #[serde(with = "parse::duration")]
    pub duration: Duration,
    /// Rate configuration
    pub rate: RateConfig,
    /// Scheduler type
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    /// Number of worker cores (0 = auto-detect)
    #[serde(default)]
    pub cores: usize,
    /// Limit on a whole request. `None` is the default of the protocol, see
    /// [`TestConfig::request_timeout`].
    #[serde(default, with = "parse::optional_duration")]
    pub timeout: Option<Duration>,
    /// Maximum concurrent in-flight requests per I/O core. When at capacity,
    /// new requests are dropped (not queued) and counted as in-flight drops.
    #[serde(default)]
    pub max_in_flight: InFlightCap,
    /// How often the coordinator runs its control loop: every 1 to 60 seconds.
    /// Default: 3 seconds ([`POLICY_TICK`]).
    /// `metrics_interval` is derived internally as `control_interval / 2`.
    #[serde(default = "defaults::control_interval", with = "parse::duration")]
    pub control_interval: Duration,
    /// Where to ask for a number that the rate can depend on, for example the
    /// load of the target.
    #[serde(default)]
    pub external_metrics: Option<MetricsSource>,
    /// Warmup duration excluded from the results. Workers run normally during
    /// warmup (connections establish, caches warm), but requests that are due
    /// in this period do not count, and neither does the time. Must be shorter
    /// than the test.
    #[serde(default, with = "parse::optional_duration")]
    pub warmup: Option<Duration>,
    /// Stop after this many total requests (across all cores), at least 1.
    #[serde(default)]
    pub max_requests: Option<u64>,
    /// Stop after this many errors, at least 1.
    #[serde(default)]
    pub max_errors: Option<u64>,
    /// Stop after this many refused or failed connections, at least 1.
    /// Connections that time out are not part of it.
    #[serde(default)]
    pub max_refused: Option<u64>,
    /// How long to wait for in-flight requests after the last one was sent.
    /// Requests that are still unfinished then are reported as abandoned.
    /// 0 does not wait at all. Default: see
    /// [`TestConfig::effective_drain_timeout`].
    #[serde(default, with = "parse::optional_duration")]
    pub drain_timeout: Option<Duration>,
    /// Whether workers poll for a few microseconds before a request is due, so
    /// that it does not start late because they were asleep. They stop when
    /// they have to wait for a CPU themselves, but do not notice when others wait
    /// because of them. Default: true.
    #[serde(default = "default_true")]
    pub spin: bool,
    /// Optional plugin configuration for custom request generation.
    /// When set, the test uses the plugin's generator instead of the default
    /// `SimpleGenerator`. In distributed mode, the leader embeds the plugin
    /// source (script text or WASM bytes) so agents can instantiate generators.
    #[serde(default)]
    pub plugin: Option<PluginConfig>,
    /// What is sent and how, with the options of the protocol. HTTP if it is missing.
    #[serde(default)]
    pub protocol: ProtocolConfig,
    /// Stop after this many bytes were received, at least 1.
    #[serde(default)]
    pub max_bytes: Option<u64>,
    /// Per-request event log configuration.
    /// When set, each I/O worker core writes an Arrow IPC file with one row
    /// per completed request (timing, status, bytes, errors).
    #[serde(default)]
    pub event_log: Option<EventLogOutput>,
    /// Path for control-plane trace recording. When set, records per-tick
    /// controller decisions to a structured file for post-test analysis.
    /// Extension determines format: `.jsonl` (default), `.arrow` (future).
    #[serde(default)]
    pub control_trace: Option<String>,
    /// What the result has to be like for the test to pass. Does not influence
    /// the test itself.
    #[serde(default)]
    pub criteria: Vec<Criterion>,
}

/// Body of an HTTP request.
///
/// In JSON, `"text"`, or `{"base64": "..."}` for what is not UTF-8.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawBody", into = "RawBody")]
pub struct RequestBody(pub Vec<u8>);

#[derive(Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "expected a string, or an object with only `base64`"
)]
enum RawBody {
    Text(String),
    Binary(Base64),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Base64 {
    #[serde(with = "crate::parse::base64_string")]
    base64: Vec<u8>,
}

impl From<RawBody> for RequestBody {
    fn from(raw: RawBody) -> Self {
        Self(match raw {
            RawBody::Text(text) => text.into_bytes(),
            RawBody::Binary(Base64 { base64 }) => base64,
        })
    }
}

impl From<RequestBody> for RawBody {
    fn from(body: RequestBody) -> Self {
        String::from_utf8(body.0)
            .map(RawBody::Text)
            .unwrap_or_else(|e| {
                let base64 = e.into_bytes();
                RawBody::Binary(Base64 { base64 })
            })
    }
}

/// It can be long, and contain secrets.
impl std::fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RequestBody({} bytes)", self.0.len())
    }
}

/// Per-request event log output configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventLogOutput {
    /// Directory path for per-core Arrow IPC files.
    /// Created automatically if it doesn't exist. A test is refused if it
    /// already has such files.
    pub output_dir: String,
    /// Fraction of requests to log (0.0-1.0). Default: 1.0 (log all).
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f64,
}

fn default_sample_rate() -> f64 {
    1.0
}

/// The protocol of a test, with all options that only some protocols have.
///
/// Every option is typed: unknown modes, framings, query types and malformed
/// hex are rejected while deserializing. The JSON form uses the same strings
/// as the command line, tagged by `type`:
/// `{"type": "Tcp", "mode": "rr", "payload_hex": "00ff", "framing": "raw", ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
// There is one of it in a test.
#[allow(clippy::large_enum_variant)]
pub enum ProtocolConfig {
    #[serde(deserialize_with = "with_path")]
    Http(HttpProtocolConfig),
    #[serde(deserialize_with = "with_path")]
    Tcp(TcpProtocolConfig),
    #[serde(deserialize_with = "with_path")]
    Udp(UdpProtocolConfig),
    #[serde(deserialize_with = "with_path")]
    Dns(DnsProtocolConfig),
    #[serde(deserialize_with = "with_path")]
    Redis(RedisProtocolConfig),
}

/// Reads the options of a protocol, with the name of the wrong one in an error. As the
/// type can come last, serde reads all of them before it, and then does not know any more
/// where it is.
fn with_path<'de, D: Deserializer<'de>, T: Deserialize<'de>>(options: D) -> Result<T, D::Error> {
    serde_path_to_error::deserialize(options).map_err(|e| {
        let path = e.path().to_string();
        match (path.as_str(), e.into_inner()) {
            (".", error) => error,
            (path, error) => serde::de::Error::custom(format_args!("{path}: {error}")),
        }
    })
}

impl Default for ProtocolConfig {
    fn default() -> Self {
        Self::Http(HttpProtocolConfig::default())
    }
}

impl ProtocolConfig {
    pub fn kind(&self) -> Protocol {
        match self {
            Self::Http(_) => Protocol::Http,
            Self::Tcp(_) => Protocol::Tcp,
            Self::Udp(_) => Protocol::Udp,
            Self::Dns(_) => Protocol::Dns,
            Self::Redis(_) => Protocol::Redis,
        }
    }

    /// The options of a test over HTTP.
    pub fn http(&self) -> Option<&HttpProtocolConfig> {
        match self {
            Self::Http(http) => Some(http),
            Self::Tcp(_) | Self::Udp(_) | Self::Dns(_) | Self::Redis(_) => None,
        }
    }

    pub fn http_mut(&mut self) -> Option<&mut HttpProtocolConfig> {
        match self {
            Self::Http(http) => Some(http),
            Self::Tcp(_) | Self::Udp(_) | Self::Dns(_) | Self::Redis(_) => None,
        }
    }

    /// How connections are used, if the protocol has any.
    pub fn connections(&self) -> Option<&ConnectionConfig> {
        match self {
            Self::Http(http) => Some(&http.connections),
            Self::Tcp(tcp) => Some(&tcp.connections),
            Self::Redis(redis) => Some(&redis.connections),
            Self::Udp(_) | Self::Dns(_) => None,
        }
    }

    pub fn connections_mut(&mut self) -> Option<&mut ConnectionConfig> {
        match self {
            Self::Http(http) => Some(&mut http.connections),
            Self::Tcp(tcp) => Some(&mut tcp.connections),
            Self::Redis(redis) => Some(&mut redis.connections),
            Self::Udp(_) | Self::Dns(_) => None,
        }
    }
}

/// HTTP test options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpProtocolConfig {
    pub method: String,
    /// Headers to add to every request
    pub headers: Vec<(String, String)>,
    /// Body of every request. A plugin makes its own.
    pub body: Option<RequestBody>,
    /// Status codes >= this threshold count as errors in metrics.
    /// Set to 0 to only count transport errors.
    /// Default: 400 (all 4xx and 5xx are errors).
    pub error_threshold: u16,
    /// HTTP version selection for load traffic.
    /// Controls ALPN negotiation and hyper client HTTP/2 settings.
    pub http_version: HttpVersion,
    /// Limit on opening a connection: name resolution, TCP connect and
    /// TLS handshake together. The request timeout applies as well.
    #[serde(with = "parse::duration")]
    pub connect_timeout: Duration,
    pub connections: ConnectionConfig,
    /// Which addresses of a target to connect to, and in which order.
    /// When unset, all of them, in the order of the resolver.
    #[serde(deserialize_with = "without_values::dns_mode")]
    pub dns_mode: Option<DnsMode>,
    /// TLS configuration for load traffic connections to the target.
    /// When set, all HTTPS connections use the specified client certs,
    /// verification settings, SNI, and cipher preferences.
    #[serde(deserialize_with = "without_values::tls_client")]
    pub tls_client: Option<TlsClientConfig>,
    /// Bandwidth limit in bits per second for modem speed simulation.
    /// When set, the HTTP executor throttles TCP reads to this rate and tunes
    /// per-socket receive buffers to create real TCP-level backpressure.
    /// Example values: 56_000 (56kbps modem), 1_000_000 (1 Mbps), 10_000_000 (10 Mbps).
    pub bandwidth: Option<u64>,
    /// Response headers to track value distributions for.
    /// Each header name listed here will have its response values counted
    /// per-core and aggregated (e.g., `["X-Cache"]` for cache-hit tracking).
    pub tracked_response_headers: Vec<String>,
    /// Enable MD5 body verification. When true, the metrics collector
    /// computes MD5 of response bodies and compares with the Content-MD5
    /// header. Mismatches are counted in MetricsSnapshot::md5_mismatches.
    pub check_md5: bool,
    /// Response headers to extract as numeric PID signals.
    /// Each configured header is parsed as f64 per-request, aggregated
    /// per metrics window, and injected into `MetricsSummary::external_signals`
    /// for use with `TargetMetric::External { name }`.
    pub response_signal_headers: Vec<ResponseSignalConfig>,
    /// Fraction of TCP reads to sample for CPU affinity observation (0.0-1.0).
    /// When > 0.0, uses io_uring linked SQEs to atomically read SO_INCOMING_CPU.
    /// Default: 0.0 (disabled).
    pub health_sample_rate: f64,
}

impl Default for HttpProtocolConfig {
    fn default() -> Self {
        Self {
            method: "GET".to_string(),
            headers: Vec::new(),
            body: None,
            error_threshold: 400,
            http_version: HttpVersion::default(),
            connect_timeout: Duration::from_secs(5),
            connections: ConnectionConfig::default(),
            dns_mode: None,
            tls_client: None,
            bandwidth: None,
            tracked_response_headers: Vec::new(),
            check_md5: false,
            response_signal_headers: Vec::new(),
            health_sample_rate: 0.0,
        }
    }
}

/// TCP test options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
    pub expect_response: bool,
    /// Larger responses are an error, for the framings where the server decides
    /// the size. Responses are only kept for a plugin that asks for their bodies;
    /// otherwise this is no limit on memory. It finds replies that do not have this
    /// framing: any text, taken for a length of 4 bytes, is more than the default.
    #[serde(
        default = "default_max_response_bytes",
        skip_serializing_if = "is_default_max_response_bytes"
    )]
    pub max_response_bytes: usize,
    /// Server-side latency injection in microseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_us: Option<u32>,
    /// Server-side error injection rate per 10,000 requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_rate: Option<u32>,
    pub connections: ConnectionConfig,
}

/// Agents of releases without this limit accept tests that do not change it.
fn is_default_max_response_bytes(max: &usize) -> bool {
    *max == default_max_response_bytes()
}

fn default_max_response_bytes() -> usize {
    128 * 1024 * 1024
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
            max_response_bytes: default_max_response_bytes(),
            latency_us: None,
            error_rate: None,
            connections: ConnectionConfig::default(),
        }
    }
}

impl TcpProtocolConfig {
    /// Whether requests end with a reply, rather than when they are sent.
    pub fn awaits_replies(&self) -> bool {
        match self.mode {
            TcpTestMode::Echo => self.expect_response,
            TcpTestMode::RR | TcpTestMode::CRR | TcpTestMode::Source => true,
            TcpTestMode::Sink | TcpTestMode::Bidir => false,
        }
    }
}

/// UDP test options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UdpProtocolConfig {
    /// Payload bytes. Hex-encoded as `payload_hex` in JSON.
    #[serde(rename = "payload_hex", with = "crate::parse::hex_string")]
    pub payload: Vec<u8>,
    /// Whether to wait for a response datagram.
    pub expect_response: bool,
    pub matching: UdpMatching,
    /// Sockets open at once per core, over all targets, for requests that
    /// expect a response and are matched [raw](UdpMatching::Raw). `None`
    /// divides half of the file descriptor limit among the cores.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_sockets: Option<usize>,
    /// How long a request can count on its socket once all of them are taken.
    /// After that, it may have to give up so that another can be sent.
    #[serde(with = "parse::duration")]
    pub loss_timeout: Duration,
}

impl Default for UdpProtocolConfig {
    fn default() -> Self {
        Self {
            payload: Vec::new(),
            expect_response: true,
            matching: UdpMatching::default(),
            max_sockets: None,
            loss_timeout: Duration::from_secs(1),
        }
    }
}

/// How UDP replies are matched to requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UdpMatching {
    /// Datagrams contain exactly the payload of the request. Since nothing in
    /// a reply says what it answers, a request that expects one has a socket
    /// of its own until it arrives.
    ///
    /// This is the default because it works with any service.
    #[default]
    Raw,
    /// Datagrams start with an 8-byte big-endian sequence number, which the
    /// server must return at the start of its reply, as an echo server does.
    /// All requests to a target share one socket, so this scales to far more
    /// requests in flight and recognises late and duplicate replies.
    Sequenced,
}

impl std::str::FromStr for UdpMatching {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, ParseError> {
        match s.to_lowercase().as_str() {
            "raw" => Ok(Self::Raw),
            "sequenced" => Ok(Self::Sequenced),
            _ => Err(ParseError(format!(
                "unknown UDP matching '{s}' (expected raw or sequenced)"
            ))),
        }
    }
}

/// DNS test options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
#[serde(default, deny_unknown_fields)]
pub struct RedisProtocolConfig {
    /// Optional AUTH password.
    #[serde(deserialize_with = "without_values::text")]
    pub password: Option<String>,
    /// Database number (SELECT).
    pub db: Option<u16>,
    /// Command sent when no plugin is configured.
    pub command: String,
    /// Arguments sent when no plugin is configured.
    pub args: Vec<String>,
    pub connections: ConnectionConfig,
}

impl std::fmt::Debug for RedisProtocolConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            password,
            db,
            command,
            args,
            connections,
        } = self;
        f.debug_struct("RedisProtocolConfig")
            .field("password", &password.as_ref().map(|_| "[redacted]"))
            .field("db", db)
            .field("command", command)
            .field("args", args)
            .field("connections", connections)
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
            connections: ConnectionConfig::default(),
        }
    }
}

/// Plugin configuration embedded in TestConfig.
///
/// Carries the plugin type and source code/binary so it can be serialized
/// over the wire from leader to agent nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginConfig {
    /// Which plugin runtime to use.
    pub plugin_type: PluginType,
    /// Plugin source: script text or WASM binary bytes.
    /// Base64 text in JSON; an array of numbers is accepted as well.
    #[serde(with = "crate::parse::base64_string")]
    pub source: Vec<u8>,
    /// What each instance of the plugin may use.
    #[serde(default)]
    pub limits: PluginLimits,
}

/// Resource limits of one plugin instance. Every core has its own instance.
///
/// A plugin that exceeds a limit while it is loading fails the test. Later,
/// it produces no request for that slot of the schedule, which counts as a
/// generator error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginLimits {
    /// Time to run the script and its `init` function.
    #[serde(with = "parse::duration")]
    pub load_timeout: Duration,
    /// Time for one call of `generate`, `on_response` or `update_targets`.
    #[serde(with = "parse::duration")]
    pub call_timeout: Duration,
    /// Memory for the plugin's own data, in MiB. A single request must not
    /// be larger than an eighth of this.
    pub memory_mb: u32,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            load_timeout: Duration::from_secs(10),
            call_timeout: Duration::from_secs(1),
            memory_mb: 128,
        }
    }
}

impl PluginLimits {
    // What can be asked for. The upper bounds matter because an agent runs
    // whatever is submitted to it.
    pub const LOAD_TIMEOUT: RangeInclusive<Duration> =
        Duration::from_millis(1)..=Duration::from_secs(60);
    pub const CALL_TIMEOUT: RangeInclusive<Duration> =
        Duration::from_millis(1)..=Duration::from_secs(10);
    pub const MEMORY_MB: RangeInclusive<u32> = 16..=2048;

    /// The longest that a worker is out of reach because of its plugin. After
    /// the last look at its commands, it can deliver responses, generate a
    /// request and deliver again. A plugin that was interrupted in one of these
    /// is loaded again for the next.
    pub fn longest_step(&self) -> Duration {
        self.load_timeout + 3 * self.call_timeout
    }

    pub fn memory_bytes(&self) -> usize {
        self.memory_mb as usize * 1024 * 1024
    }

    /// The largest request the plugin may produce.
    pub fn request_bytes(&self) -> usize {
        self.memory_bytes() / 8
    }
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
    /// Get the initial RPS from the rate config.
    pub fn initial_rps(&self) -> f64 {
        self.rate.initial_rps()
    }
}

impl RateConfig {
    pub const DEFAULT_RPS: f64 = 100.0;

    /// The rate a test starts at.
    pub fn initial_rps(&self) -> f64 {
        match self {
            RateConfig::Static { rps } => *rps,
            RateConfig::Step { steps } => steps.first().map(|(_, rps)| *rps).unwrap_or(100.0),
            RateConfig::Adaptive {
                warmup,
                initial_rps,
                bounds,
                ..
            } => warmup
                .as_ref()
                .map(|w| w.rps)
                .or(*initial_rps)
                .unwrap_or(0.0)
                .max(bounds.lowest_rate()),
        }
    }
}

impl TestConfig {
    /// Highest total rate the configured rate control can reach by itself.
    pub fn rate_ceiling(&self) -> f64 {
        match &self.rate {
            RateConfig::Static { rps } => *rps,
            RateConfig::Step { steps } => steps.iter().map(|(_, rps)| *rps).fold(0.0, f64::max),
            RateConfig::Adaptive { bounds, .. } => bounds.max_rps,
        }
    }

    /// Limit on a whole request: what was configured, or else the default of the
    /// protocol.
    pub fn request_timeout(&self) -> Duration {
        let default = || self.protocol.kind().facts().default_request_timeout;
        self.timeout.unwrap_or_else(default)
    }

    /// Limit on connections per core and target, 0 if there is none: what was
    /// configured, or else the default of the protocol.
    pub fn max_connections(&self) -> usize {
        let default = self.protocol.kind().facts().default_max_connections;
        let connections = self.protocol.connections();
        let configured = connections.and_then(|c| c.max_connections);
        configured.or(default).unwrap_or(0)
    }

    /// The longest that is waited for in-flight requests by default.
    pub const MAX_DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

    /// How long workers wait for in-flight requests at the end of the test.
    ///
    /// By default just over the request timeout, so that every request gets
    /// its outcome, but at most
    /// [`MAX_DEFAULT_DRAIN_TIMEOUT`](Self::MAX_DEFAULT_DRAIN_TIMEOUT).
    pub fn effective_drain_timeout(&self) -> Duration {
        const MARGIN: Duration = Duration::from_millis(250);
        let default = self.request_timeout().saturating_add(MARGIN);
        self.drain_timeout
            .unwrap_or(default.min(Self::MAX_DEFAULT_DRAIN_TIMEOUT))
            // Keeps deadline arithmetic from overflowing if nobody has validated it.
            .min(crate::validation::MAX_DURATION)
    }
}

/// Stands for a secret.
const NOT_STORED: &str = "[not stored]";

impl TestConfig {
    /// The fields that must not be written to a disk.
    fn secrets(&mut self) -> Vec<&mut String> {
        // Without `..`, so that a new field needs a decision.
        let Self {
            targets,
            external_metrics,
            protocol,

            // Often what makes a test understandable later.
            plugin: _,
            // Not for secrets.
            duration: _,
            rate: _,
            scheduler: _,
            cores: _,
            timeout: _,
            max_in_flight: _,
            control_interval: _,
            warmup: _,
            max_requests: _,
            max_errors: _,
            max_refused: _,
            max_bytes: _,
            drain_timeout: _,
            spin: _,
            event_log: _,
            control_trace: _,
            criteria: _,
        } = self;
        let mut secrets = Vec::new();
        match protocol {
            ProtocolConfig::Http(http) => {
                let HttpProtocolConfig {
                    tls_client,

                    // As above.
                    headers: _,
                    body: _,
                    // Not for secrets.
                    method: _,
                    error_threshold: _,
                    http_version: _,
                    connect_timeout: _,
                    connections: _,
                    dns_mode: _,
                    bandwidth: _,
                    tracked_response_headers: _,
                    check_md5: _,
                    response_signal_headers: _,
                    health_sample_rate: _,
                } = http;
                if let Some(tls) = tls_client {
                    secrets.extend(tls.private_keys(NOT_STORED));
                }
            }
            ProtocolConfig::Redis(redis) => {
                let RedisProtocolConfig {
                    password,
                    db: _,
                    command: _,
                    args: _,
                    connections: _,
                } = redis;
                secrets.extend(password);
            }
            ProtocolConfig::Tcp(_) | ProtocolConfig::Udp(_) | ProtocolConfig::Dns(_) => {}
        }
        let metrics_url = external_metrics
            .iter_mut()
            .map(|MetricsSource { url, field: _ }| url);
        // Targets with a password are refused, but older releases stored them.
        let urls = metrics_url.chain(targets);
        secrets.extend(urls.filter(|url| **url == NOT_STORED || has_credentials(url)));
        secrets
    }

    /// Replace passwords and private keys by a note that they are missing.
    /// Returns whether there were any.
    pub fn withhold_secrets(&mut self) -> bool {
        let mut withheld = false;
        for secret in self.secrets() {
            withheld |= *secret != NOT_STORED;
            *secret = NOT_STORED.into();
        }
        withheld
    }

    /// Whether something was [withheld](Self::withhold_secrets), so that the
    /// test cannot be run any more.
    pub fn lacks_secrets(&mut self) -> bool {
        self.secrets().iter().any(|secret| *secret == NOT_STORED)
    }

    /// One-line summary of the test configuration for display in listings.
    pub fn summary(&self) -> String {
        let rate_desc = match &self.rate {
            RateConfig::Static { rps } => format!("Static {rps:.0} RPS"),
            RateConfig::Step { steps } => format!("Step ({} phases)", steps.len()),
            RateConfig::Adaptive {
                bounds,
                constraints,
                ..
            } => format!(
                "Adaptive {:.0}-{:.0} RPS, {} constraints",
                bounds.min_rps,
                bounds.max_rps,
                constraints.len()
            ),
        };
        let n_targets = self.targets.len();
        format!(
            "{rate_desc}, {}, {n_targets} target(s)",
            format_duration(self.duration)
        )
    }
}

/// What [`TestConfig::default`] has, for fields that are missing in JSON.
mod defaults {
    use super::{Duration, TestConfig};

    pub fn control_interval() -> Duration {
        TestConfig::default().control_interval
    }
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            targets: vec!["http://localhost:8080".to_string()],
            duration: Duration::from_secs(10),
            rate: RateConfig::Static {
                rps: RateConfig::DEFAULT_RPS,
            },
            scheduler: SchedulerConfig::default(),
            cores: 0,
            timeout: None,
            max_in_flight: InFlightCap::default(),
            control_interval: POLICY_TICK,
            external_metrics: None,
            warmup: None,
            max_requests: None,
            max_errors: None,
            max_refused: None,
            max_bytes: None,
            drain_timeout: None,
            spin: true,
            plugin: None,
            protocol: ProtocolConfig::default(),
            event_log: None,
            control_trace: None,
            criteria: Vec::new(),
        }
    }
}

/// Which scheduling discipline to use for request timing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
///
/// Deserializing checks the shape only; call [`RateConfig::validate`] to check
/// the values. `netanvil_core::build_rate_controller` does so.
///
/// In JSON, `type` says which one it is: `{"type": "Static", "rps": 100}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum RateConfig {
    /// Constant request rate.
    Static { rps: f64 },
    /// Rate changes at specified time offsets. Vec of (offset_from_start, rps).
    Step {
        #[serde(with = "parse::steps")]
        steps: Vec<(Duration, f64)>,
    },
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
        /// How rate increases when no constraints object. `None` means +10% per
        /// [`POLICY_TICK`] with default congestion avoidance.
        #[serde(default)]
        increase: Option<IncreasePolicyConfig>,
        /// Post-backoff increase suppression.
        #[serde(default)]
        cooldown: Option<CooldownPolicyConfig>,
        /// Known-good rate floor (prevents deep drops on transient spikes).
        /// `None` (field omitted) uses the default floor. In JSON,
        /// `"floor": null` disables it and reads back as
        /// [`FloorPolicyConfig::disabled`].
        #[serde(
            default,
            deserialize_with = "floor_or_disabled",
            skip_serializing_if = "Option::is_none"
        )]
        floor: Option<FloorPolicyConfig>,
        /// Rate-of-change limits (asymmetric: increases bounded more tightly
        /// than decreases).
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

/// How connections are used, for the protocols that have any.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectionConfig {
    /// Maximum concurrent connections per core and target. Requests beyond it
    /// wait for a connection, and the wait is part of their latency.
    /// `Some(0)` = unlimited. `None` is the default of the protocol, see
    /// [`TestConfig::max_connections`]. For TCP and Redis, all targets together
    /// are also limited to the core's share of half the open files limit.
    pub max_connections: Option<usize>,
    /// Connection lifecycle policy
    pub connection_policy: ConnectionPolicy,
    /// Open TCP connections with TCP Fast Open (RFC 7413): the first request
    /// leaves together with the SYN, if the server has handed out a cookie
    /// before. Says nothing about connections that are used again.
    pub tcp_fast_open: bool,
}

/// Limit on concurrent in-flight requests per I/O core.
///
/// In JSON: `0` or `"auto"`, `"unlimited"`, or a positive number.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InFlightCap {
    /// As many as a target that never answers could accumulate: rate ceiling
    /// × request timeout / cores, but between 1,024 and 4,096 per core. When
    /// the rate can be changed from outside, the ceiling is unknown and the
    /// upper bound applies.
    #[default]
    Auto,
    /// No limit. A stalled target then accumulates tasks until they time out.
    Unlimited,
    Limit(NonZeroUsize),
}

impl InFlightCap {
    /// Between these is what [`Auto`](Self::Auto) allows.
    pub const AUTO: RangeInclusive<usize> = 1024..=4096;

    /// The limit for one core, or `None` for unlimited.
    ///
    /// `rate_ceiling` is the highest total rate the test can reach, if known.
    pub fn resolve(
        self,
        rate_ceiling: Option<f64>,
        request_timeout: Duration,
        num_cores: usize,
    ) -> Option<usize> {
        match self {
            Self::Unlimited => None,
            Self::Limit(n) => Some(n.get()),
            Self::Auto => Some(rate_ceiling.map_or(*Self::AUTO.end(), |rps| {
                let worst_case = rps * request_timeout.as_secs_f64() / num_cores.max(1) as f64;
                // Saturating cast: huge values become usize::MAX, NaN becomes 0.
                (worst_case.ceil() as usize).clamp(*Self::AUTO.start(), *Self::AUTO.end())
            })),
        }
    }
}

impl From<usize> for InFlightCap {
    /// Zero means [`Auto`](Self::Auto), as in the JSON format.
    fn from(n: usize) -> Self {
        NonZeroUsize::new(n).map_or(Self::Auto, Self::Limit)
    }
}

impl std::str::FromStr for InFlightCap {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "unlimited" => Ok(Self::Unlimited),
            _ => s.parse::<usize>().map(Self::from).map_err(|_| {
                format!("invalid in-flight limit '{s}': expected 'auto', 'unlimited' or a number")
            }),
        }
    }
}

impl Serialize for InFlightCap {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // Auto stays a number so that nodes predating this type can read it.
        match self {
            Self::Auto => s.serialize_u64(0),
            Self::Unlimited => s.serialize_str("unlimited"),
            Self::Limit(n) => s.serialize_u64(n.get() as u64),
        }
    }
}

impl<'de> Deserialize<'de> for InFlightCap {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(usize),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Number(n) => Ok(n.into()),
            Raw::Text(s) => s.parse().map_err(serde::de::Error::custom),
        }
    }
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            max_connections: None,
            connection_policy: ConnectionPolicy::KeepAlive,
            tcp_fast_open: false,
        }
    }
}

/// DNS resolution preference for target hostname lookup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
/// HTTP/1.1 connections are closed by sending `Connection: close` with the last
/// request. Over HTTP/2, which has no such header, the client closes the connection itself
/// once the response is complete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ConnectionPolicy {
    /// Always reuse connections via HTTP keep-alive.
    /// This is the default and matches standard HTTP/1.1 behavior.
    KeepAlive,

    /// Close the connection after every request.
    /// Forces a new TCP connection (+ TLS handshake) for each request. The
    /// handshakes are full ones, without session resumption, here and with
    /// `NoReuse`, but not with `Mixed`.
    /// Useful for testing connection establishment rate.
    AlwaysNew,

    /// Open a new connection for every request but don't close old ones.
    /// Old connections are intentionally leaked (fd stays open) so the
    /// server sees idle persistent connections accumulating.
    /// Does NOT send `Connection: close` — connections appear keep-alive.
    /// Useful for stress-testing server idle connection handling.
    /// Users need high ulimits (each request opens a new fd), and
    /// `max_connections` cannot be combined with this.
    NoReuse,

    /// Mixed behavior simulating realistic client populations.
    /// A configurable fraction of requests reuse connections; the
    /// remainder force new connections.
    Mixed {
        /// Fraction of requests that reuse existing connections (0.0-1.0).
        /// The remainder send `Connection: close`.
        persistent_ratio: f64,
        /// How many requests a connection carries before it is closed,
        /// sampled for each connection.
        /// None = unlimited (close only based on persistent_ratio).
        connection_lifetime: Option<CountDistribution>,
    },
}

// `CountDistribution` (= `ValueDistribution<u32>`) is defined in
// `crate::distribution` and re-exported from `crate::lib`.

/// TLS configuration for HTTP executor connections to the target.
///
/// Controls client certificates, server verification, SNI, and cipher
/// selection for load traffic connections. It has nothing to do with the
/// certificates of leaders and agents.
///
/// Certificates and keys are given as the path of a PEM file or as the PEM
/// text itself. The text travels with the test to agents; a path has to exist
/// on each of them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsClientConfig {
    /// Client certificate (leaf + optional chain).
    #[serde(default, deserialize_with = "without_values::text")]
    pub client_cert: Option<String>,
    /// Client private key (PKCS#1, PKCS#8 or SEC1).
    #[serde(default, deserialize_with = "without_values::text")]
    pub client_key: Option<String>,
    /// CA certificate for server verification. When set with
    /// `verify_server: true`, only this CA is trusted.
    #[serde(default, deserialize_with = "without_values::text")]
    pub ca_cert: Option<String>,
    /// Whether to verify the server's certificate. Default: true.
    #[serde(default = "default_true", deserialize_with = "without_values::boolean")]
    pub verify_server: bool,
    /// Name to send as SNI and to expect in the server's certificate,
    /// instead of the host of the URL. The Host header is not affected.
    #[serde(default, deserialize_with = "without_values::text")]
    pub sni_override: Option<String>,
    /// OpenSSL-style cipher string. Filters rustls cipher suites to
    /// only those matching. Only modern AEAD suites are available;
    /// legacy ciphers (RC4, DES, CBC) will produce an error.
    #[serde(default, deserialize_with = "without_values::text")]
    pub cipher_list: Option<String>,
    /// Disable TLS session resumption. When true, every connection
    /// performs a full handshake (equivalent to legacy `-ctxreset 0`).
    #[serde(default, deserialize_with = "without_values::boolean")]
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

/// Reads settings that someone may confuse with a private key. serde's errors
/// quote what they do not expect, and an agent sends them back.
pub(crate) mod without_values {
    use super::{DnsMode, TlsClientConfig};
    use serde::de::value::MapAccessDeserializer;
    use serde::de::{Deserialize, Deserializer, Error, MapAccess, Visitor};

    fn read<'de, D, T>(deserializer: D, expected: &str) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        T::deserialize(deserializer).map_err(|_| unexpected(expected))
    }

    fn unexpected<E: Error>(expected: &str) -> E {
        E::custom(format_args!("invalid value, expected {expected}"))
    }

    pub fn boolean<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
        read(deserializer, "true or false")
    }

    pub fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
        read(deserializer, "a string")
    }

    pub fn dns_mode<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<DnsMode>, D::Error> {
        read(deserializer, "V4, V6, PreferV4 or PreferV6")
    }

    /// The errors of the fields are kept.
    pub fn tls_client<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<TlsClientConfig>, D::Error> {
        struct Settings;

        impl<'de> Visitor<'de> for Settings {
            type Value = Option<TlsClientConfig>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("TLS settings")
            }

            fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_str<E: Error>(self, _: &str) -> Result<Self::Value, E> {
                Err(unexpected("an object"))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                TlsClientConfig::deserialize(MapAccessDeserializer::new(map)).map(Some)
            }
        }

        deserializer.deserialize_any(Settings)
    }
}

impl TlsClientConfig {
    /// Whether a certificate or key setting is PEM text rather than a path.
    pub fn is_inline_pem(source: &str) -> bool {
        source.contains("-----BEGIN ")
    }

    /// Replace the paths of certificates and keys by the contents of the
    /// files, so that the settings work on another machine.
    ///
    /// Errors do not repeat the settings, as someone may give the key itself
    /// where a path is expected.
    pub fn embed_files(&mut self) -> std::result::Result<(), String> {
        for (what, source) in [
            ("client certificate", &mut self.client_cert),
            ("client key", &mut self.client_key),
            ("CA certificate", &mut self.ca_cert),
        ] {
            let Some(source) = source else { continue };
            if Self::is_inline_pem(source) {
                continue;
            }
            let data = std::fs::read(&*source)
                .map_err(|e| format!("cannot read the file with the {what}: {e}"))?;
            *source = String::from_utf8(data)
                .ok()
                .filter(|text| Self::is_inline_pem(text))
                .ok_or_else(|| format!("the file with the {what} is not in PEM format"))?;
        }
        Ok(())
    }

    /// The settings with a private key, or where `placeholder` stands for one.
    pub(crate) fn private_keys<'a>(
        &'a mut self,
        placeholder: &'a str,
    ) -> impl Iterator<Item = &'a mut String> {
        let Self {
            client_cert,
            client_key,
            ca_cert,
            verify_server: _,
            sni_override: _,
            cipher_list: _,
            disable_session_resumption: _,
        } = self;
        let certs = [client_cert, ca_cert];
        let with_key = move |pem: &&mut String| holds_key(pem) || **pem == placeholder;
        let certs = certs.into_iter().flatten().filter(with_key);
        certs.chain(client_key)
    }

    /// Whether these settings contain a private key or the path of one. A PEM
    /// file with a certificate can hold its key as well.
    pub fn has_private_key(&self) -> bool {
        let certs = [&self.client_cert, &self.ca_cert];
        self.client_key.is_some() || certs.into_iter().flatten().any(|pem| holds_key(pem))
    }
}

/// Leaves out the private key.
fn holds_key(pem: &str) -> bool {
    pem.contains("PRIVATE KEY-----")
}

impl std::fmt::Debug for TlsClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let show = |pem: &Option<String>| {
            let pem = pem.as_deref();
            pem.map(|pem| if holds_key(pem) { "[hidden]" } else { pem }.to_owned())
        };
        f.debug_struct("TlsClientConfig")
            .field("client_cert", &show(&self.client_cert))
            .field("client_key", &self.client_key.as_ref().map(|_| "[hidden]"))
            .field("ca_cert", &show(&self.ca_cert))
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
/// and can be the metric of a constraint through [`ExternalMetricRef`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[derive(Debug, Clone, PartialEq, Copy, Default, Serialize, Deserialize)]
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
// External signals
// ---------------------------------------------------------------------------

fn default_stale_ticks() -> u32 {
    3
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

/// Behavior once a signal has been missing for longer than
/// `stale_after_ticks`. Shorter gaps always hold the rate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum MissingSignalBehavior {
    /// Leave the decision to the other constraints. If none of them has data
    /// either, the rate is held: it never rises without evidence.
    Ignore,
    /// Suppress rate increases but don't back off.
    #[default]
    Hold,
    /// Treat as worst-case violation (repeated hard backoff).
    Backoff,
}

// ---------------------------------------------------------------------------
// Adaptive controller config types
// ---------------------------------------------------------------------------

fn default_persistence() -> u32 {
    1
}

/// Reference to a metric source — either a built-in internal metric or an
/// external signal endpoint.
///
/// In JSON, an internal metric is its name (`"LatencyP99"`) and an external one
/// an object (`{"name": "load"}`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum MetricRef {
    Internal(InternalMetric),
    External(ExternalMetricRef),
}

// Derived `untagged` decoding would replace the reason for an error with
// "data did not match any variant". The JSON type tells the variants apart.
impl<'de> Deserialize<'de> for MetricRef {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        use serde::de::{value, MapAccess, Visitor};

        struct MetricVisitor;

        impl<'de> Visitor<'de> for MetricVisitor {
            type Value = MetricRef;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(
                    "the name of an internal metric or an object with the `name` of an \
                     external signal",
                )
            }

            fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<MetricRef, E> {
                InternalMetric::deserialize(value::StrDeserializer::new(name))
                    .map(MetricRef::Internal)
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<MetricRef, A::Error> {
                ExternalMetricRef::deserialize(value::MapAccessDeserializer::new(map))
                    .map(MetricRef::External)
            }
        }

        de.deserialize_any(MetricVisitor)
    }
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
#[serde(deny_unknown_fields)]
pub struct ExternalMetricRef {
    pub name: String,
    #[serde(default)]
    pub direction: SignalDirection,
    /// How long the signal may be absent before `on_missing` applies, in ticks
    /// of [`POLICY_TICK`] (default 3, i.e. 9 s). The rate is held meanwhile. For
    /// a signal whose values are usually further apart than a tick, this many
    /// times that distance.
    #[serde(default = "default_stale_ticks")]
    pub stale_after_ticks: u32,
    #[serde(default)]
    pub on_missing: MissingSignalBehavior,
}

impl ExternalMetricRef {
    pub fn new(name: impl Into<String>, direction: SignalDirection) -> Self {
        Self {
            name: name.into(),
            direction,
            stale_after_ticks: default_stale_ticks(),
            on_missing: MissingSignalBehavior::default(),
        }
    }
}

/// A single constraint in the Adaptive rate controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ConstraintConfig {
    Threshold(ThresholdConstraintConfig),
    Setpoint(SetpointConstraintConfig),
}

/// Configuration for a threshold-based (AIMD) constraint.
///
/// The threshold is the limit that is enforced, in the metric's own unit:
/// milliseconds for latency, percent for `ErrorRate`, a fraction (0-1) for
/// `TimeoutFraction` and `InFlightDropFraction`, the signal's unit for external
/// signals. Growth slows down as the metric approaches the limit, stops at 95%
/// of it, and the rate is cut once the metric reaches it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "RawThreshold")]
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
    /// How long a violation must last before the rate is cut: `n` means it is
    /// seen over `n - 1` ticks of [`POLICY_TICK`] after it first appears. A
    /// value above three times the threshold is acted on at once.
    #[serde(default = "default_persistence")]
    pub persistence: u32,
    /// Extra patience for mild violations that we did not cause. When set, a
    /// violation below `threshold * self_caused_cap` that does not follow a
    /// recent rate increase must last 3 ticks longer before the rate is cut.
    #[serde(default)]
    pub self_caused_cap: Option<f64>,
    #[serde(default)]
    pub backoff: Option<BackoffConfig>,
}

/// Flat wire form of [`ThresholdConstraintConfig`]. `ThresholdSource` is
/// flattened into it, which rules out `deny_unknown_fields` on the real type.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawThreshold {
    id: String,
    metric: MetricRef,
    smoother: Option<SmootherConfig>,
    class_override: Option<ConstraintClassConfig>,
    threshold: Option<f64>,
    threshold_from_baseline: Option<BaselineMultiplier>,
    #[serde(default = "default_persistence")]
    persistence: u32,
    self_caused_cap: Option<f64>,
    backoff: Option<BackoffConfig>,
}

impl TryFrom<RawThreshold> for ThresholdConstraintConfig {
    type Error = String;

    fn try_from(raw: RawThreshold) -> Result<Self, String> {
        let threshold_source = match (raw.threshold, raw.threshold_from_baseline) {
            (Some(threshold), None) => ThresholdSource::Absolute { threshold },
            (None, Some(threshold_from_baseline)) => ThresholdSource::FromBaseline {
                threshold_from_baseline,
            },
            _ => {
                return Err(format!(
                    "constraint '{}': set exactly one of `threshold` and \
                     `threshold_from_baseline`",
                    raw.id
                ))
            }
        };
        Ok(Self {
            id: raw.id,
            metric: raw.metric,
            smoother: raw.smoother,
            class_override: raw.class_override,
            threshold_source,
            persistence: raw.persistence,
            self_caused_cap: raw.self_caused_cap,
            backoff: raw.backoff,
        })
    }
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
#[serde(deny_unknown_fields)]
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

impl BaselineMultiplier {
    pub const DEFAULT_FLOOR_MS: f64 = 4.0;
}

fn default_baseline_floor_ms() -> f64 {
    BaselineMultiplier::DEFAULT_FLOOR_MS
}

/// Configuration for a setpoint-tracking (PID) constraint.
///
/// `target` is in the metric's own unit: milliseconds for latency, percent for
/// `ErrorRate`, Mbps for throughput, the signal's unit for external signals.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetpointConstraintConfig {
    pub id: String,
    pub metric: MetricRef,
    #[serde(default)]
    pub smoother: Option<SmootherConfig>,
    pub target: f64,
    #[serde(default)]
    pub gains: GainsConfig,
}

/// How PID gains are determined for a setpoint constraint.
///
/// The controller works on the logarithm of the rate and on the relative error
/// `e = (target - value) / target` (sign flipped for signals where lower is
/// worse), so gains depend neither on the metric's unit nor on the rate:
///
/// ```text
/// change of ln(rate) = kp * (change of e) + ki_per_s * e * dt + kd_s * (change of de/dt)
/// ```
///
/// In JSON, `{"kp": .., "ki_per_s": .., "kd_s": ..}` selects `Manual` (`kd_s` may be
/// omitted) and `{"autotune_duration": .., "smoothing": ..}` or `{}` selects
/// `Auto`. Any other field, or a mix of the two, is an error.
///
/// `kp` = 0.05 and `ki` = 0.005 are steady for the latency of a queue near its
/// capacity, at the price of about `ln(factor) / ki` seconds to raise the rate by
/// a factor. Several times higher gains make the rate of a queue oscillate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged, try_from = "RawGains")]
pub enum GainsConfig {
    /// Measure the target's response near the setpoint and derive the gains.
    Auto {
        /// How long one step-response measurement may wait for the target to
        /// respond; it ends earlier when the response is complete. Raised to
        /// 12 control intervals, to 36 s and to three feedback delays if
        /// shorter, because less data cannot identify the target. A response
        /// that is visible but still incomplete is followed for up to four
        /// times as long.
        #[serde(with = "parse::duration")]
        autotune_duration: Duration,
        /// EMA weight of a new sample over one [`POLICY_TICK`], in (0, 1].
        /// Used unless the constraint sets a `smoother`.
        smoothing: f64,
    },
    Manual {
        /// Dimensionless: change in ln(rate) per unit of relative error. With
        /// 0.05, a metric that moves 10% of the target away changes the rate by
        /// 0.5%.
        kp: f64,
        /// Per second: with 0.005, a metric 10% below target raises the rate by
        /// 0.05% every second. Must be positive, or the target is never reached.
        ki_per_s: f64,
        /// Seconds: change in ln(rate) per unit of relative error per second.
        /// 0 is a good default; the metrics are noisy.
        kd_s: f64,
    },
}

impl GainsConfig {
    pub const DEFAULT_AUTOTUNE_DURATION: Duration = Duration::from_secs(3);
    pub const DEFAULT_SMOOTHING: f64 = 0.3;
}

/// Flat wire form of [`GainsConfig`]. Decoding the union of all fields first
/// is what lets a wrong or mixed field be reported instead of being dropped.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGains {
    kp: Option<f64>,
    ki_per_s: Option<f64>,
    kd_s: Option<f64>,
    #[serde(default, with = "parse::optional_duration")]
    autotune_duration: Option<Duration>,
    smoothing: Option<f64>,
}

impl TryFrom<RawGains> for GainsConfig {
    type Error = String;

    fn try_from(raw: RawGains) -> Result<Self, String> {
        let manual = raw.kp.is_some() || raw.ki_per_s.is_some() || raw.kd_s.is_some();
        let auto = raw.autotune_duration.is_some() || raw.smoothing.is_some();
        match (manual, auto) {
            (true, true) => Err("gains: use either kp/ki_per_s/kd_s or \
                                 autotune_duration/smoothing, not both"
                .into()),
            (true, false) => Ok(GainsConfig::Manual {
                kp: raw.kp.ok_or("gains: missing field `kp`")?,
                ki_per_s: raw.ki_per_s.ok_or("gains: missing field `ki_per_s`")?,
                kd_s: raw.kd_s.unwrap_or(0.0),
            }),
            (false, _) => Ok(GainsConfig::Auto {
                autotune_duration: raw
                    .autotune_duration
                    .unwrap_or(GainsConfig::DEFAULT_AUTOTUNE_DURATION),
                smoothing: raw.smoothing.unwrap_or(GainsConfig::DEFAULT_SMOOTHING),
            }),
        }
    }
}

impl Default for GainsConfig {
    fn default() -> Self {
        GainsConfig::Auto {
            autotune_duration: Self::DEFAULT_AUTOTUNE_DURATION,
            smoothing: Self::DEFAULT_SMOOTHING,
        }
    }
}

/// Rate bounds for the Adaptive controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundsConfig {
    pub min_rps: f64,
    pub max_rps: f64,
}

impl BoundsConfig {
    /// The lowest rate the controller will go to: `min_rps`, or a probe of
    /// 1 rps when that is 0. A feedback controller that stops sending also stops
    /// measuring, so it could never find out that the target has recovered.
    pub fn lowest_rate(&self) -> f64 {
        if self.min_rps > 0.0 {
            self.min_rps
        } else {
            self.max_rps.min(1.0)
        }
    }
}

/// Warmup phase configuration for the Adaptive controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmupConfig {
    pub rps: f64,
    #[serde(with = "parse::duration")]
    pub duration: Duration,
}

/// Signal smoother configuration.
///
/// Both filters are defined per [`POLICY_TICK`] and rescaled to the control
/// interval, so they delay the signal by the same time at any interval: an EMA
/// weight `alpha` applies per 3 s, and a median of `size` spans `size - 1`
/// ticks of 3 s (never fewer than `size` samples).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum SmootherConfig {
    None,
    Ema { alpha: f64 },
    Median { size: usize },
}

/// Backoff factor overrides for threshold constraints.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackoffConfig {
    #[serde(default = "default_gentle")]
    pub gentle: f64,
    #[serde(default = "default_moderate")]
    pub moderate: f64,
    #[serde(default = "default_hard")]
    pub hard: f64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            gentle: default_gentle(),
            moderate: default_moderate(),
            hard: default_hard(),
        }
    }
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
#[serde(deny_unknown_fields)]
pub struct CongestionAvoidanceConfig {
    /// Switch from multiplicative to additive increase when `current_rate`
    /// exceeds this fraction of the last failure rate. Default: 0.85.
    #[serde(default = "default_ca_trigger_threshold")]
    pub trigger_threshold: f64,
    /// Additive increase per [`POLICY_TICK`] = `failure_rate × this`. Default: 0.01.
    #[serde(default = "default_ca_additive_fraction")]
    pub additive_fraction: f64,
    /// EMA smoothing on the failure-rate estimate. Default: 0.3.
    #[serde(default = "default_ca_failure_rate_alpha")]
    pub failure_rate_alpha: f64,
}

impl Default for CongestionAvoidanceConfig {
    fn default() -> Self {
        Self {
            trigger_threshold: default_ca_trigger_threshold(),
            additive_fraction: default_ca_additive_fraction(),
            failure_rate_alpha: default_ca_failure_rate_alpha(),
        }
    }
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
///
/// Growth is proportional to time, but one update never grows the rate by more
/// than one [`POLICY_TICK`] worth: with a longer control interval, the rate
/// would otherwise leap past the limit between two measurements.
///
/// Growth is also subject to [`RateChangeLimitsConfig`], so an additive
/// increment above the relative limit is spread over several ticks at low rates.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum IncreasePolicyConfig {
    /// Rate grows by `factor` per clean [`POLICY_TICK`] (1.10 = +10% per 3 s).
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
    /// Fixed increment (requests per second) per clean [`POLICY_TICK`].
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
#[serde(deny_unknown_fields)]
pub struct CooldownPolicyConfig {
    /// Minimum cooldown after a backoff, in ticks of [`POLICY_TICK`].
    #[serde(default = "default_cooldown_min_ticks")]
    pub min_ticks: u32,
    /// Cooldown duration = recovery_estimate × this multiplier.
    #[serde(default = "default_cooldown_multiplier")]
    pub recovery_multiplier: f64,
    /// Time from a rate change until the metrics fully show its effect. The
    /// rate is cut at most once per delay. By default it is measured: one
    /// control interval, plus the p99 latency, plus the smoother's lag. Set it
    /// when a signal lags for other reasons.
    #[serde(
        default,
        with = "parse::optional_duration",
        skip_serializing_if = "Option::is_none"
    )]
    pub feedback_delay: Option<Duration>,
}

impl Default for CooldownPolicyConfig {
    fn default() -> Self {
        Self {
            min_ticks: default_cooldown_min_ticks(),
            recovery_multiplier: default_cooldown_multiplier(),
            feedback_delay: None,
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
///
/// A rate counts as good once every constraint has been satisfied at it for
/// several consecutive windows (at least 3 and at least 9 s). The floor limits
/// how far one operating-point backoff may go. It never raises the rate, never
/// limits a catastrophic backoff, and is discarded when a violation persists at
/// the floor for a feedback delay. Set `"floor": null` in JSON, or use
/// [`FloorPolicyConfig::disabled`], to turn it off.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloorPolicyConfig {
    /// Floor = known-good rate × fraction (e.g., 0.80 = 80%). 0 disables it.
    #[serde(default = "default_floor_fraction")]
    pub fraction: f64,
    /// The known-good rate decays by 5% each time this passes without the
    /// controller having proven a rate at least as high.
    #[serde(default = "default_floor_window", with = "parse::duration")]
    pub window: Duration,
}

impl FloorPolicyConfig {
    /// A policy that applies no floor.
    pub fn disabled() -> Self {
        Self {
            fraction: 0.0,
            window: default_floor_window(),
        }
    }
}

impl Default for FloorPolicyConfig {
    fn default() -> Self {
        Self {
            fraction: default_floor_fraction(),
            window: default_floor_window(),
        }
    }
}

/// Only called when the field is present, so `None` here is an explicit `null`.
fn floor_or_disabled<'de, D>(de: D) -> Result<Option<FloorPolicyConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let floor = Option::<FloorPolicyConfig>::deserialize(de)?;
    Ok(Some(floor.unwrap_or_else(FloorPolicyConfig::disabled)))
}

fn default_floor_fraction() -> f64 {
    0.80
}
fn default_floor_window() -> Duration {
    Duration::from_secs(60)
}

/// Rate-of-change limits per [`POLICY_TICK`] (3 s). Asymmetric: increases are bounded
/// more tightly than decreases to prevent overshoot while allowing
/// aggressive backoff. At control intervals above 3 s, the limit for decreases
/// compounds; the one for increases applies to each update, because nothing is
/// measured in between.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateChangeLimitsConfig {
    /// Maximum increase as a fraction (e.g., 0.20 = +20% per 3 s).
    #[serde(default = "default_max_increase")]
    pub max_increase_pct: f64,
    /// Maximum decrease as a fraction (e.g., 0.50 = at most half in 3 s).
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
            config.max_connections
        };
        assert_eq!(limit(&json), None);
        json["max_connections"] = 100.into();
        assert_eq!(limit(&json), Some(100));
        json.as_object_mut().unwrap().remove("max_connections");
        assert_eq!(limit(&json), None);
    }

    /// A key can end up in any field.
    #[test]
    fn errors_about_tls_settings_do_not_repeat_values() {
        let read = |tls: serde_json::Value, dns_mode: serde_json::Value| {
            let mut json = serde_json::to_value(TestConfig::default()).unwrap();
            json["protocol"]["tls_client"] = tls;
            json["protocol"]["dns_mode"] = dns_mode;
            let test = serde_json::from_str::<TestConfig>(&json.to_string());
            test.map(|test| test.protocol.http().unwrap().tls_client.clone())
                .map_err(|e| e.to_string())
        };
        let null = serde_json::Value::Null;
        let key = "MIIEvQIBADANBgkqhkiG9w0B";
        for (tls, dns_mode, expected) in [
            (key.into(), null.clone(), "expected an object"),
            (
                serde_json::json!({"verify_server": key}),
                null.clone(),
                "true or false",
            ),
            (
                serde_json::json!({"disable_session_resumption": key}),
                null.clone(),
                "true or false",
            ),
            (
                serde_json::json!({"client_key": 12345678}),
                null.clone(),
                "expected a string",
            ),
            (null.clone(), key.into(), "expected V4"),
        ] {
            let error = read(tls, dns_mode).unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(error.contains("line 1 column"), "{error}");
            assert!(
                !error.contains(&key[..8]) && !error.contains("12345678"),
                "{error}"
            );
        }
        assert!(read(null.clone(), "V6".into()).unwrap().is_none());
        let tls = serde_json::json!({"cipher_list": "a", "verify_server": false});
        let tls = read(tls, null).unwrap();
        assert!(matches!(tls, Some(tls) if !tls.verify_server));
    }

    #[test]
    fn errors_about_options_of_a_protocol_name_the_option() {
        for (json, expected) in [
            (
                r#"{"headers": [["a", "b"], "c"], "type": "Http"}"#,
                "headers[1]: invalid type",
            ),
            (
                r#"{"type": "Http", "connections": {"max_connections": -1}}"#,
                "connections.max_connections: invalid value",
            ),
            (
                r#"{"type": "Udp", "loss_timeout": "soon"}"#,
                "loss_timeout: ",
            ),
            (
                r#"{"type": "Http", "method": "GET", "method": "PUT"}"#,
                "duplicate field `method`",
            ),
            (
                r#"{"type": "Udp", "method": "GET"}"#,
                "method: unknown field",
            ),
        ] {
            let error = serde_json::from_str::<ProtocolConfig>(json).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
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
        assert!(tls.has_private_key());

        let combined = "-----BEGIN CERTIFICATE-----\n-----BEGIN EC PRIVATE KEY-----\nsecret";
        let tls = TlsClientConfig {
            client_cert: Some(combined.into()),
            ..Default::default()
        };
        assert!(!format!("{tls:?}").contains("secret"));
        assert!(tls.has_private_key());
        assert!(!TlsClientConfig::default().has_private_key());
    }

    #[test]
    fn in_flight_cap_json_forms() {
        let parse = |json: &str| serde_json::from_str::<InFlightCap>(json);
        let limit = InFlightCap::from(7);
        assert_eq!(parse("0").unwrap(), InFlightCap::Auto);
        assert_eq!(parse("\"auto\"").unwrap(), InFlightCap::Auto);
        assert_eq!(parse("\"unlimited\"").unwrap(), InFlightCap::Unlimited);
        assert_eq!(parse("7").unwrap(), limit);
        assert!(parse("\"many\"").is_err());
        assert!(parse("-1").is_err());

        for cap in [InFlightCap::Auto, InFlightCap::Unlimited, limit] {
            let json = serde_json::to_string(&cap).unwrap();
            assert_eq!(parse(&json).unwrap(), cap);
        }
        // Readable by nodes that only know numbers.
        assert_eq!(serde_json::to_string(&InFlightCap::Auto).unwrap(), "0");
    }

    #[test]
    fn auto_in_flight_cap_is_always_finite() {
        let timeout = Duration::from_secs(10);
        let auto = |rate| InFlightCap::Auto.resolve(rate, timeout, 2).unwrap();
        assert_eq!(auto(Some(400.0)), 2_000);
        assert_eq!(auto(Some(0.0)), 1_024);
        assert_eq!(auto(Some(1e30)), 4_096);
        assert_eq!(auto(Some(f64::NAN)), 1_024);
        assert_eq!(auto(None), 4_096);
        assert_eq!(InFlightCap::Unlimited.resolve(None, timeout, 2), None);
        assert_eq!(InFlightCap::from(7).resolve(None, timeout, 2), Some(7));
    }

    /// Also in a configuration that was not made from arguments.
    #[test]
    fn the_default_request_timeout_depends_on_the_protocol() {
        let timeout = |protocol: ProtocolConfig, explicit: Option<&str>| {
            let mut config = serde_json::to_value(TestConfig::default()).unwrap();
            config["protocol"] = serde_json::to_value(protocol).unwrap();
            config["timeout"] = explicit.into();
            let config: TestConfig = serde_json::from_value(config).unwrap();
            config.request_timeout().as_secs()
        };
        let udp = || ProtocolConfig::Udp(Default::default());
        for (protocol, seconds) in [
            (ProtocolConfig::default(), 30),
            (ProtocolConfig::Tcp(Default::default()), 30),
            (ProtocolConfig::Redis(Default::default()), 30),
            (udp(), 5),
            (ProtocolConfig::Dns(Default::default()), 5),
        ] {
            assert_eq!(timeout(protocol, None), seconds);
        }
        assert_eq!(timeout(udp(), Some("30s")), 30);
    }

    #[test]
    fn drain_timeout_follows_the_request_timeout_up_to_a_cap() {
        let mut config = TestConfig {
            timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        };
        assert_eq!(
            config.effective_drain_timeout(),
            Duration::from_millis(2250)
        );
        config.timeout = Some(Duration::from_secs(60));
        assert_eq!(config.effective_drain_timeout(), Duration::from_secs(10));
        config.drain_timeout = Some(Duration::from_secs(45));
        assert_eq!(config.effective_drain_timeout(), Duration::from_secs(45));
        config.drain_timeout = Some(Duration::MAX);
        assert!(config.effective_drain_timeout() <= crate::validation::MAX_DURATION);
        config.drain_timeout = Some(Duration::ZERO);
        assert_eq!(config.effective_drain_timeout(), Duration::ZERO);
    }
}
