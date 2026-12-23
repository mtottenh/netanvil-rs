use anyhow::Result;
use clap::Parser;

mod access;
mod commands;
mod output;
mod parsing;
mod target_args;

/// Build version string: "0.1.14 (abc1234)" or "0.1.14 (abc1234-dirty)".
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("NETANVIL_GIT_HASH"),
    ")",
);

#[derive(Parser)]
#[command(name = "netanvil-cli")]
#[command(about = "High-performance HTTP load testing")]
#[command(version)]
struct Cli {
    /// Enable debug/trace logging (equivalent to RUST_LOG=debug)
    #[arg(long, global = true)]
    debug: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Run a load test
    Test {
        /// Target URL(s). Specify multiple times for round-robin.
        #[arg(long, required_unless_present = "plugin", num_args = 1..)]
        url: Vec<String>,

        #[command(flatten)]
        plugin: parsing::PluginArgs,

        /// HTTP method
        #[arg(long, default_value = "GET")]
        method: String,

        /// Target requests per second (initial RPS for PID mode)
        #[arg(long, default_value = "100")]
        rps: f64,

        /// Test duration (e.g. "10s", "1m", "500ms")
        #[arg(long, default_value = "10s")]
        duration: String,

        /// Rate control mode: "static", "step", "pid", "ramp", or "adaptive"
        #[arg(long, default_value = "static")]
        rate_mode: String,

        /// Step definition for step mode: "0s:100,5s:500,10s:200"
        #[arg(long)]
        steps: Option<String>,

        /// PID target metric: "latency-p50", "latency-p90", "latency-p99", "error-rate"
        #[arg(long, default_value = "latency-p99")]
        pid_metric: String,

        /// PID target value (e.g. 200.0 for 200ms latency, or 5.0 for 5% error rate)
        #[arg(long, default_value = "200.0")]
        pid_target: f64,

        /// PID proportional gain (omit for autotuning)
        #[arg(long)]
        pid_kp: Option<f64>,

        /// PID integral gain (omit for autotuning)
        #[arg(long)]
        pid_ki: Option<f64>,

        /// PID derivative gain (omit for autotuning)
        #[arg(long)]
        pid_kd: Option<f64>,

        /// PID minimum RPS
        #[arg(long, default_value = "10")]
        pid_min_rps: f64,

        /// PID maximum RPS
        #[arg(long, default_value = "10000")]
        pid_max_rps: f64,

        /// PID constraint for composite mode. Repeatable.
        /// Format: "metric < value" (e.g. "latency-p99 < 500", "error-rate < 2",
        /// "external:load < 80"). When specified, finds the max RPS where ALL
        /// constraints are satisfied.
        #[arg(long = "pid-constraint", num_args = 1)]
        pid_constraints: Vec<String>,

        /// How long autotuning may wait for the target to respond (e.g. "60s").
        /// Raised to 12 control intervals and to 36s if shorter.
        /// Only used when PID gains are not manually specified.
        #[arg(long, default_value = "3s")]
        pid_autotune_duration: String,

        /// Scheduling discipline: "constant" or "poisson"
        #[arg(long, default_value = "constant")]
        scheduler: String,

        /// Number of worker cores (0 = auto-detect)
        #[arg(long, default_value = "0")]
        cores: usize,

        /// Per-request timeout (e.g. "10s") [default: 5s for UDP and DNS,
        /// otherwise 30s]
        #[arg(long)]
        timeout: Option<String>,

        /// How long to wait for in-flight requests at the end of the test.
        /// Default: slightly more than --timeout, at most 10s.
        #[arg(long)]
        drain_timeout: Option<String>,

        /// Maximum concurrent requests per core: "auto", "unlimited" or a
        /// number. Requests beyond the limit are dropped and counted. Auto
        /// allows for the rate and timeout, between 1024 and 4096.
        #[arg(long, default_value = "auto")]
        max_in_flight: netanvil_types::InFlightCap,

        /// Add a header to every request (format: "Name: Value"). Repeatable.
        #[arg(long = "header", short = 'H', num_args = 1)]
        headers: Vec<String>,

        /// HTTP status codes >= this value count as errors (0 = transport errors only)
        #[arg(long, default_value = "400")]
        error_threshold: u16,

        /// Connection policy: "keepalive", "always-new", "no-reuse" (a new
        /// connection per request while the old ones stay open), or "mixed"
        #[arg(long, default_value = "keepalive")]
        connection_policy: String,

        /// For mixed policy: fraction of requests that reuse connections (0.0-1.0)
        #[arg(long, default_value = "0.7")]
        persistent_ratio: f64,

        /// Connection lifetime distribution: how many requests per connection.
        /// Format: "fixed:100", "uniform:50,200", "normal:100,20" (mean,stddev).
        /// Omit for unlimited.
        #[arg(long)]
        conn_lifetime: Option<String>,

        /// Output format: "text" (human-readable) or "json" (machine-readable to stdout)
        #[arg(long, default_value = "text")]
        output: String,

        /// Enable HTTP control API on this port (e.g. 8080). Allows mid-test
        /// rate changes, target updates, and live metrics via curl. Only
        /// reachable from this machine unless a token is configured.
        #[arg(long)]
        api_port: Option<u16>,

        #[command(flatten)]
        api_token: access::ApiToken,

        /// HTTP version: "1.1" (default), "2" (h2 over TLS), "2c" (h2 cleartext),
        /// "auto" (ALPN negotiation). Only applies to HTTP targets.
        #[arg(long, default_value = "1.1")]
        http_version: String,

        /// Bandwidth limit for modem speed simulation. Throttles TCP reads to
        /// create real server-side backpressure. Accepts human-friendly values:
        /// "56k" (56 kbps), "384k", "1m" (1 Mbps), "10m", or raw bps "56000".
        #[arg(long)]
        bandwidth: Option<String>,

        /// Extract numeric value from a response header for PID rate control.
        /// Format: "Header-Name" or "Header-Name:aggregation" where aggregation
        /// is "mean" (default), "max", or "last".
        /// Use with --rate-mode pid --pid-metric external:Header-Name.
        /// Repeatable for multiple signals.
        #[arg(long = "response-signal", num_args = 1)]
        response_signals: Vec<String>,

        // ── TCP/UDP-specific flags ──
        /// Payload as UTF-8 string (for tcp:// and udp:// protocols)
        #[arg(long)]
        payload: Option<String>,

        /// Payload as hex-encoded bytes (for tcp:// and udp:// protocols)
        #[arg(long)]
        payload_hex: Option<String>,

        /// Payload from file (for tcp:// and udp:// protocols)
        #[arg(long)]
        payload_file: Option<String>,

        /// TCP framing mode: "raw", "length-prefix:1|2|4", "delimiter", "fixed:N"
        #[arg(long, default_value = "raw")]
        framing: String,

        /// Delimiter bytes for TCP delimiter framing (default: "\r\n")
        #[arg(long, default_value = r"\r\n")]
        delimiter: String,

        /// Don't wait for a response (fire-and-forget mode for TCP/UDP)
        #[arg(long)]
        no_response: bool,

        /// Test mode for TCP/UDP: "echo" (default), "rr", "stream", "maerts", "bidir"
        #[arg(long, default_value = "echo")]
        mode: String,

        /// Request payload size (distribution) for RR protocol mode.
        /// Accepts: bare integer "1200", or distribution syntax:
        /// "fixed:1200", "uniform:200,1500", "normal:800,200",
        /// "weighted:200@30,1200@50,1500@20"
        #[arg(long)]
        request_size: Option<String>,

        /// Response payload size (distribution) for RR/SOURCE/BIDIR modes.
        /// Same syntax as --request-size.
        #[arg(long)]
        response_size: Option<String>,

        /// Chunk size in bytes for stream modes (default: 65536)
        #[arg(long, default_value = "65536")]
        chunk_size: usize,

        // ── DNS-specific flags ──
        /// Comma-separated domain names to query (for dns:// protocol)
        #[arg(long)]
        dns_domains: Option<String>,

        /// DNS query type: A, AAAA, MX, CNAME, TXT, NS, SOA, PTR, SRV, ANY
        #[arg(long, default_value = "A")]
        dns_query_type: String,

        // ── Ramp mode flags ──
        /// Duration of warmup phase to learn baseline latency (e.g. "10s")
        #[arg(long, default_value = "10s")]
        ramp_warmup: String,

        /// Acceptable latency multiplier over baseline.
        /// E.g., 3.0 means "p99 can be 3x the warmup baseline before backing off"
        #[arg(long, default_value = "3.0")]
        ramp_multiplier: f64,

        /// Maximum error rate (%) before forcing rate reduction in ramp mode
        #[arg(long, default_value = "5.0")]
        ramp_max_errors: f64,

        /// Floor applied to warmup baseline before multiplying (ms).
        /// Prevents sub-ms services from getting thresholds below the OS
        /// jitter envelope (default 4ms suits 100Hz-tick kernels).
        #[arg(long, default_value = "4.0")]
        baseline_floor: f64,

        // ── Adaptive mode shortcut flags ──
        /// Latency limit: back off when p99 exceeds this value (ms).
        /// Creates a Threshold constraint. Use with --rate-mode adaptive.
        #[arg(long)]
        latency_limit: Option<f64>,

        /// Error rate limit: back off when error rate exceeds this (%).
        /// Overrides --ramp-max-errors for adaptive mode.
        #[arg(long)]
        error_rate_limit: Option<f64>,

        /// Latency setpoint: PID tracks this p99 value (ms).
        /// Creates a Setpoint constraint with auto-tuned gains.
        #[arg(long)]
        latency_setpoint: Option<f64>,

        /// Load full rate config from a JSON file.
        /// The file should contain a RateConfig::Adaptive JSON object.
        #[arg(long)]
        rate_config: Option<String>,

        // ── Event logging flags ──
        /// Directory for per-request Arrow IPC event logs. Each I/O worker core
        /// writes an events_core_N.arrow file for post-test statistical analysis.
        #[arg(long)]
        event_log_dir: Option<String>,

        /// Fraction of requests to include in the event log (0.0-1.0).
        /// Default: 1.0 (log all requests). Use lower values at high RPS.
        #[arg(long, default_value = "1.0")]
        event_sample_rate: f64,

        // ── Connection health flags ──
        /// Fraction of HTTP socket reads after which to sample the connection
        /// (0.0-1.0): the CPU that received the data (SO_INCOMING_CPU) and the
        /// state of the TCP connection (TCP_INFO). Default: 0.0 (disabled).
        #[arg(long, default_value = "0.0")]
        health_sample_rate: f64,

        // ── Control trace flags ──
        /// Record per-tick controller decisions to a structured JSONL file.
        /// Enables post-test analysis and replay through alternate configs.
        /// Only active with adaptive rate control.
        #[arg(long)]
        control_trace: Option<String>,

        // ── TCP injection flags ──
        /// Server-side latency injection in microseconds (TCP only).
        /// Adds a sleep before each server response. Uses v2 protocol header.
        #[arg(long)]
        latency_us: Option<u32>,

        /// Server-side error injection rate per 10,000 requests (TCP only).
        /// Server truncates responses at this rate, causing client-side errors.
        #[arg(long)]
        error_rate: Option<u32>,

        #[command(flatten)]
        udp: parsing::UdpArgs,

        #[command(flatten)]
        target: target_args::TargetArgs,
    },

    /// Run as a remotely controllable agent node
    Agent {
        /// Address to listen on: a port (9090) or addr:port (10.0.0.2:9090).
        /// When only a port is given, binds to all interfaces if a token or
        /// certificates are configured, and to 127.0.0.1 otherwise.
        #[arg(long, default_value = "9090")]
        listen: String,

        /// Human-readable node identifier for metrics labels and logging.
        /// Defaults to <hostname>:<port> if not specified.
        #[arg(long)]
        node_id: Option<String>,

        /// Number of worker cores (0 = auto-detect)
        #[arg(long, default_value = "0")]
        cores: usize,

        /// Accept JavaScript plugins. Only for agents that get their tests
        /// from people you trust: the limits of these plugins can be evaded.
        #[cfg(feature = "v8")]
        #[arg(long)]
        allow_js_plugins: bool,

        /// Most memory in MiB that a test may allow each instance of its plugin
        /// (one per core). Default: half of the memory divided by the number
        /// of cores, at least 128 and at most 2048.
        #[arg(long)]
        max_plugin_memory: Option<u32>,

        /// Longest --plugin-load-timeout that a test may ask for
        #[arg(long, default_value = "30s")]
        max_plugin_load_timeout: String,

        /// Longest --plugin-call-timeout that a test may ask for
        #[arg(long, default_value = "5s")]
        max_plugin_call_timeout: String,

        /// Plain HTTP port for Prometheus metrics scraping, on all interfaces.
        /// When running with mTLS, Prometheus can scrape this port
        /// without client certificates. Only serves metrics. Requires the
        /// metrics token if there is one.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[command(flatten)]
        access: access::AgentAccess,

        #[command(flatten)]
        metrics_access: access::MetricsAccess,

        #[command(flatten)]
        exposure: access::Exposure,

        /// Migrate system threads off hot-path CPU cores before starting.
        /// Shields timer and I/O worker cores from scheduling noise by
        /// moving non-essential threads (including other processes) to the
        /// housekeeping core. Requires CAP_SYS_NICE for cross-process migration.
        #[arg(long)]
        isolate_cpus: bool,
    },

    /// Run as distributed test leader, coordinating agent nodes
    Leader {
        /// Agent addresses (host:port), comma-separated
        #[arg(long, required = true, value_delimiter = ',')]
        workers: Vec<String>,

        /// Target URL(s). An HTTP plugin that returns full URLs can do without.
        #[arg(long, required_unless_present = "plugin", num_args = 1..)]
        url: Vec<String>,

        #[command(flatten)]
        plugin: parsing::PluginArgs,

        /// HTTP method
        #[arg(long, default_value = "GET")]
        method: String,

        /// Target requests per second (total across all agents)
        #[arg(long, default_value = "100")]
        rps: f64,

        /// Test duration (e.g. "10s", "1m")
        #[arg(long, default_value = "10s")]
        duration: String,

        /// Rate control mode: "static", "step", "pid", "ramp", or "adaptive"
        #[arg(long, default_value = "static")]
        rate_mode: String,

        /// Step definitions for step mode
        #[arg(long)]
        steps: Option<String>,

        /// PID target metric
        #[arg(long, default_value = "latency-p99")]
        pid_metric: String,

        /// PID target value
        #[arg(long, default_value = "200.0")]
        pid_target: f64,

        /// PID proportional gain (omit for autotuning)
        #[arg(long)]
        pid_kp: Option<f64>,

        /// PID integral gain (omit for autotuning)
        #[arg(long)]
        pid_ki: Option<f64>,

        /// PID derivative gain (omit for autotuning)
        #[arg(long)]
        pid_kd: Option<f64>,

        /// PID minimum RPS
        #[arg(long, default_value = "10")]
        pid_min_rps: f64,

        /// PID maximum RPS
        #[arg(long, default_value = "10000")]
        pid_max_rps: f64,

        /// PID constraint for composite mode. Repeatable.
        #[arg(long = "pid-constraint", num_args = 1)]
        pid_constraints: Vec<String>,

        /// How long autotuning may wait for the target to respond.
        /// Raised to 12 control intervals and to 36s if shorter.
        #[arg(long, default_value = "3s")]
        pid_autotune_duration: String,

        /// Number of worker cores per agent (0 = auto-detect)
        #[arg(long, default_value = "0")]
        cores: usize,

        /// Per-request timeout [default: 5s for UDP and DNS, otherwise 30s]
        #[arg(long)]
        timeout: Option<String>,

        /// How long to wait for in-flight requests at the end of the test.
        /// Default: slightly more than --timeout, at most 10s.
        #[arg(long)]
        drain_timeout: Option<String>,

        /// Maximum concurrent requests per core of each agent: "auto",
        /// "unlimited" or a number. Requests beyond the limit are dropped and
        /// counted. Auto allows for the rate and timeout, between 1024 and 4096.
        #[arg(long, default_value = "auto")]
        max_in_flight: netanvil_types::InFlightCap,

        /// Headers to add to every request
        #[arg(long = "header", short = 'H', num_args = 1)]
        headers: Vec<String>,

        /// HTTP status error threshold
        #[arg(long, default_value = "400")]
        error_threshold: u16,

        /// External metrics URL for PID control (JSON endpoint on target)
        #[arg(long)]
        external_metrics_url: Option<String>,

        /// JSON field to extract from external metrics
        #[arg(long)]
        external_metrics_field: Option<String>,

        #[command(flatten)]
        agents: access::AgentCredentials,

        /// HTTP version: "1.1" (default), "2" (h2 over TLS), "2c" (h2 cleartext),
        /// "auto" (ALPN negotiation). Only applies to HTTP targets.
        #[arg(long, default_value = "1.1")]
        http_version: String,

        /// Extract numeric value from a response header for PID rate control.
        /// Format: "Header-Name" or "Header-Name:aggregation" (mean/max/last).
        /// Repeatable for multiple signals.
        #[arg(long = "response-signal", num_args = 1)]
        response_signals: Vec<String>,

        // ── TCP/UDP-specific flags (same as Test command) ──
        /// Payload as UTF-8 string (for tcp:// and udp:// protocols)
        #[arg(long)]
        payload: Option<String>,

        /// Payload as hex-encoded bytes (for tcp:// and udp:// protocols)
        #[arg(long)]
        payload_hex: Option<String>,

        /// Payload from file (for tcp:// and udp:// protocols)
        #[arg(long)]
        payload_file: Option<String>,

        /// TCP framing mode: "raw", "length-prefix:1|2|4", "delimiter", "fixed:N"
        #[arg(long, default_value = "raw")]
        framing: String,

        /// Delimiter bytes for TCP delimiter framing (default: "\r\n")
        #[arg(long, default_value = r"\r\n")]
        delimiter: String,

        /// Don't wait for a response (fire-and-forget mode for TCP/UDP)
        #[arg(long)]
        no_response: bool,

        /// Test mode for TCP/UDP: "echo" (default), "rr", "stream", "maerts", "bidir"
        #[arg(long, default_value = "echo")]
        mode: String,

        /// Request payload size (distribution) for RR protocol mode.
        /// Same syntax as test command --request-size.
        #[arg(long)]
        request_size: Option<String>,

        /// Response payload size (distribution) for RR/SOURCE/BIDIR modes.
        /// Same syntax as test command --response-size.
        #[arg(long)]
        response_size: Option<String>,

        /// Chunk size in bytes for stream modes (default: 65536)
        #[arg(long, default_value = "65536")]
        chunk_size: usize,

        // ── DNS-specific flags ──
        /// Comma-separated domain names to query (for dns:// protocol)
        #[arg(long)]
        dns_domains: Option<String>,

        /// DNS query type: A, AAAA, MX, CNAME, TXT, NS, SOA, PTR, SRV, ANY
        #[arg(long, default_value = "A")]
        dns_query_type: String,

        // ── Ramp mode flags ──
        /// Duration of warmup phase to learn baseline latency (e.g. "10s")
        #[arg(long, default_value = "10s")]
        ramp_warmup: String,

        /// Acceptable latency multiplier over baseline.
        /// E.g., 3.0 means "p99 can be 3x the warmup baseline before backing off"
        #[arg(long, default_value = "3.0")]
        ramp_multiplier: f64,

        /// Maximum error rate (%) before forcing rate reduction in ramp mode
        #[arg(long, default_value = "5.0")]
        ramp_max_errors: f64,

        /// Floor applied to warmup baseline before multiplying (ms).
        /// Prevents sub-ms services from getting thresholds below the OS
        /// jitter envelope (default 4ms suits 100Hz-tick kernels).
        #[arg(long, default_value = "4.0")]
        baseline_floor: f64,

        // ── Adaptive mode shortcut flags ──
        /// Latency limit: back off when p99 exceeds this value (ms).
        #[arg(long)]
        latency_limit: Option<f64>,

        /// Error rate limit: back off when error rate exceeds this (%).
        #[arg(long)]
        error_rate_limit: Option<f64>,

        /// Latency setpoint: PID tracks this p99 value (ms).
        #[arg(long)]
        latency_setpoint: Option<f64>,

        /// Load full rate config from a JSON file.
        #[arg(long)]
        rate_config: Option<String>,

        /// Port for the leader's Prometheus metrics endpoint.
        /// Exposes aggregated metrics at /metrics/prometheus for single-target scraping.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[command(flatten)]
        metrics_access: access::MetricsAccess,

        /// Output format: "text" (human-readable to stderr) or "json" (machine-readable to stdout)
        #[arg(long, default_value = "text")]
        output: String,

        /// Fraction of HTTP socket reads after which to sample the connection
        /// (0.0-1.0): the CPU that received the data (SO_INCOMING_CPU) and the
        /// state of the TCP connection (TCP_INFO). Default: 0.0 (disabled).
        #[arg(long, default_value = "0.0")]
        health_sample_rate: f64,

        /// Record per-tick controller decisions to a structured JSONL file.
        #[arg(long)]
        control_trace: Option<String>,

        #[command(flatten)]
        target: target_args::TargetArgs,

        /// Send the private key of --target-key to the agents even if the
        /// connections to them are not encrypted (no --tls-ca, --tls-cert and
        /// --tls-key), so that anyone on the network can read it
        #[arg(long)]
        allow_unencrypted_target_key: bool,
    },

    /// Run as a persistent leader daemon with HTTP API and test queue
    LeaderServer {
        /// Listen address of the HTTP API: a port (8080) or addr:port.
        /// When only a port is given, binds to all interfaces if a token or
        /// certificates are configured, and to 127.0.0.1 otherwise.
        #[arg(long, default_value = "8080")]
        listen: String,

        /// Agent addresses (host:port), comma-separated
        #[arg(long, value_delimiter = ',', required = true)]
        workers: Vec<String>,

        /// Directory for storing test results
        #[arg(long, default_value = "/opt/netanvil-rs/results")]
        results_dir: String,

        /// Maximum number of completed test results to keep
        #[arg(long, default_value = "100")]
        max_results: usize,

        /// Port for the dedicated Prometheus metrics endpoint.
        /// Exposes the same aggregated metrics as one-shot mode,
        /// so Prometheus config is identical regardless of leader mode.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[command(flatten)]
        metrics_access: access::MetricsAccess,

        #[command(flatten)]
        agents: access::AgentCredentials,

        #[command(flatten)]
        access: access::ApiAccess,

        #[command(flatten)]
        exposure: access::Exposure,

        /// Refuse submitted tests that have an external metrics URL, which the
        /// leader would have to poll. The one given here is used regardless.
        #[arg(long)]
        no_submitted_metrics_url: bool,

        /// Optional URL to poll for external metrics
        #[arg(long)]
        external_metrics_url: Option<String>,

        /// JSON field name to extract from external metrics
        #[arg(long)]
        external_metrics_field: Option<String>,
    },
}

fn main() -> Result<()> {
    // Install the ring crypto provider for rustls before any TLS usage.
    // Without this, rustls 0.23 panics on auto-detection when no single
    // provider feature is unambiguously enabled across the dependency tree.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to install rustls crypto provider");

    let cli = Cli::parse();

    let env_filter = match tracing_subscriber::EnvFilter::try_from_default_env() {
        Ok(filter) => filter,
        Err(_) => {
            let level = if cli.debug { "debug" } else { "info" };
            tracing_subscriber::EnvFilter::new(level)
        }
    };

    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    // Connections are limited to what this allows, so go on with less.
    if let Err(e) = netanvil_runner::raise_descriptor_limit() {
        tracing::debug!("cannot raise the limit on open files: {e}");
    }

    match cli.command {
        Commands::Test {
            url,
            plugin,
            method,
            rps,
            duration,
            rate_mode,
            steps,
            pid_metric,
            pid_target,
            pid_kp,
            pid_ki,
            pid_kd,
            pid_min_rps,
            pid_max_rps,
            scheduler,
            cores,
            timeout,
            drain_timeout,
            max_in_flight,
            headers,
            error_threshold,
            pid_constraints,
            pid_autotune_duration,
            connection_policy,
            persistent_ratio,
            conn_lifetime,
            output,
            api_port,
            api_token,
            http_version,
            bandwidth,
            response_signals,
            payload,
            payload_hex,
            payload_file,
            framing,
            delimiter,
            no_response,
            mode,
            request_size,
            response_size,
            chunk_size: _,
            dns_domains,
            dns_query_type,
            ramp_warmup,
            ramp_multiplier,
            ramp_max_errors,
            baseline_floor,
            latency_limit,
            error_rate_limit,
            latency_setpoint,
            rate_config,
            event_log_dir,
            event_sample_rate,
            health_sample_rate,
            control_trace,
            latency_us,
            error_rate,
            udp,
            target,
        } => commands::test::run(
            url,
            plugin,
            method,
            rps,
            duration,
            rate_mode,
            steps,
            pid_metric,
            pid_target,
            pid_kp,
            pid_ki,
            pid_kd,
            pid_min_rps,
            pid_max_rps,
            scheduler,
            cores,
            timeout,
            drain_timeout,
            max_in_flight,
            headers,
            error_threshold,
            pid_constraints,
            pid_autotune_duration,
            connection_policy,
            persistent_ratio,
            conn_lifetime,
            output,
            api_port,
            api_token,
            http_version,
            bandwidth,
            response_signals,
            payload,
            payload_hex,
            payload_file,
            framing,
            delimiter,
            no_response,
            mode,
            request_size,
            response_size,
            dns_domains,
            dns_query_type,
            ramp_warmup,
            ramp_multiplier,
            ramp_max_errors,
            baseline_floor,
            latency_limit,
            error_rate_limit,
            latency_setpoint,
            rate_config,
            event_log_dir,
            event_sample_rate,
            health_sample_rate,
            control_trace,
            latency_us,
            error_rate,
            udp,
            target,
        )?,

        Commands::Agent {
            listen,
            node_id,
            cores,
            #[cfg(feature = "v8")]
            allow_js_plugins,
            max_plugin_memory,
            max_plugin_load_timeout,
            max_plugin_call_timeout,
            metrics_port,
            access,
            metrics_access,
            exposure,
            isolate_cpus,
        } => {
            #[cfg(feature = "v8")]
            if allow_js_plugins {
                netanvil_runner::allow_js_plugins();
            }
            commands::agent::run(
                listen,
                node_id,
                cores,
                metrics_port,
                access,
                metrics_access,
                exposure,
                isolate_cpus,
                max_plugin_memory,
                &max_plugin_load_timeout,
                &max_plugin_call_timeout,
            )?
        }

        Commands::Leader {
            workers,
            url,
            plugin,
            method,
            rps,
            duration,
            rate_mode,
            steps,
            pid_metric,
            pid_target,
            pid_kp,
            pid_ki,
            pid_kd,
            pid_min_rps,
            pid_max_rps,
            pid_constraints,
            pid_autotune_duration,
            cores,
            timeout,
            drain_timeout,
            max_in_flight,
            headers,
            error_threshold,
            external_metrics_url,
            external_metrics_field,
            agents,
            http_version,
            response_signals,
            payload,
            payload_hex,
            payload_file,
            framing,
            delimiter: _,
            no_response,
            mode,
            request_size,
            response_size,
            chunk_size: _,
            dns_domains,
            dns_query_type,
            ramp_warmup,
            ramp_multiplier,
            ramp_max_errors,
            baseline_floor,
            latency_limit,
            error_rate_limit,
            latency_setpoint,
            rate_config,
            metrics_port,
            metrics_access,
            output,
            health_sample_rate,
            control_trace,
            target,
            allow_unencrypted_target_key,
        } => commands::leader::run(
            workers,
            url,
            plugin,
            method,
            rps,
            duration,
            rate_mode,
            steps,
            pid_metric,
            pid_target,
            pid_kp,
            pid_ki,
            pid_kd,
            pid_min_rps,
            pid_max_rps,
            pid_constraints,
            pid_autotune_duration,
            cores,
            timeout,
            drain_timeout,
            max_in_flight,
            headers,
            error_threshold,
            external_metrics_url,
            external_metrics_field,
            agents,
            http_version,
            response_signals,
            payload,
            payload_hex,
            payload_file,
            framing,
            no_response,
            mode,
            request_size,
            response_size,
            dns_domains,
            dns_query_type,
            ramp_warmup,
            ramp_multiplier,
            ramp_max_errors,
            baseline_floor,
            latency_limit,
            error_rate_limit,
            latency_setpoint,
            rate_config,
            metrics_port,
            metrics_access,
            output,
            health_sample_rate,
            control_trace,
            target,
            allow_unencrypted_target_key,
        )?,

        Commands::LeaderServer {
            listen,
            workers,
            results_dir,
            max_results,
            metrics_port,
            metrics_access,
            agents,
            access,
            exposure,
            no_submitted_metrics_url,
            external_metrics_url,
            external_metrics_field,
        } => commands::leader_server::run(
            listen,
            workers,
            results_dir,
            max_results,
            metrics_port,
            metrics_access,
            agents,
            access,
            exposure,
            no_submitted_metrics_url,
            external_metrics_url,
            external_metrics_field,
        )?,
    }

    Ok(())
}
