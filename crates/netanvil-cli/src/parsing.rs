//! Translating command-line flags into a `TestConfig`.
//!
//! The syntax of single values (durations, distributions, framings, ...) is
//! defined in `netanvil_types::parse`; this module only knows about flags.

// The `--pid-*` flags are accepted but no rate mode reads them.
#![allow(dead_code)]

use std::time::Duration;

use anyhow::{Context, Result};

pub use netanvil_types::parse::parse_duration;
use netanvil_types::parse::{decode_hex, parse_distribution, split_list, unescape_bytes};
use netanvil_types::{
    BaselineMultiplier, BoundsConfig, ConnectionPolicy, ConstraintClassConfig, ConstraintConfig,
    DnsProtocolConfig, GainsConfig, HttpVersion, InternalMetric, MetricRef, PluginConfig,
    PluginLimits, PluginType, Protocol, ProtocolConfig, RateConfig, RedisProtocolConfig,
    ResponseSignalConfig, SchedulerConfig, SetpointConstraintConfig, SignalAggregation,
    TargetMetric, TcpFraming, TcpProtocolConfig, TcpTestMode, ThresholdConstraintConfig,
    ThresholdSource, UdpMatching, UdpProtocolConfig, ValueDistribution, WarmupConfig,
};

pub fn parse_header(s: &str) -> Result<(String, String)> {
    let (name, value) = s
        .split_once(':')
        .context("header must be in 'Name: Value' format")?;
    Ok((name.trim().to_string(), value.trim().to_string()))
}

pub fn parse_scheduler(s: &str) -> Result<SchedulerConfig> {
    match s.to_lowercase().as_str() {
        "constant" | "const" => Ok(SchedulerConfig::ConstantRate),
        "poisson" => Ok(SchedulerConfig::Poisson { seed: None }),
        other => anyhow::bail!("unknown scheduler: {other} (use 'constant' or 'poisson')"),
    }
}

pub fn parse_target_metric(s: &str) -> Result<TargetMetric> {
    // Check for "external:name" prefix first
    if let Some(name) = s.strip_prefix("external:") {
        return Ok(TargetMetric::External {
            name: name.to_string(),
        });
    }
    match s.to_lowercase().as_str() {
        "latency-p50" | "p50" => Ok(TargetMetric::LatencyP50),
        "latency-p90" | "p90" => Ok(TargetMetric::LatencyP90),
        "latency-p99" | "p99" => Ok(TargetMetric::LatencyP99),
        "error-rate" | "errors" => Ok(TargetMetric::ErrorRate),
        "throughput-send" | "throughput" | "send-mbps" => Ok(TargetMetric::ThroughputSend),
        "throughput-recv" | "recv-mbps" => Ok(TargetMetric::ThroughputRecv),
        other => anyhow::bail!(
            "unknown PID metric: {other} (use 'latency-p50', 'latency-p90', 'latency-p99', \
             'error-rate', 'throughput-send', 'throughput-recv', or 'external:<name>')"
        ),
    }
}

/// Parsed constraint: metric and limit value.
pub struct ParsedConstraint {
    pub metric: TargetMetric,
    pub limit: f64,
}

/// Parse a PID constraint string: "metric < value" or "metric > value".
/// Only '<' (upper limit) is supported for now.
pub fn parse_pid_constraint(s: &str) -> Result<ParsedConstraint> {
    let parts: Vec<&str> = s.split('<').collect();
    if parts.len() != 2 {
        anyhow::bail!(
            "constraint must be in 'metric < value' format (e.g. 'latency-p99 < 500'), got: {s}"
        );
    }
    let metric = parse_target_metric(parts[0].trim())?;
    let limit: f64 = parts[1]
        .trim()
        .parse()
        .context("invalid numeric limit in constraint")?;
    Ok(ParsedConstraint { metric, limit })
}

/// Parse step definitions: "0s:100,5s:500,10s:200"
pub fn parse_steps(s: &str) -> Result<Vec<(Duration, f64)>> {
    let mut steps = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let (time_str, rps_str) = part
            .split_once(':')
            .context("step must be in 'duration:rps' format (e.g. '5s:500')")?;
        let time = parse_duration(time_str.trim())?;
        let rps: f64 = rps_str.trim().parse().context("invalid RPS in step")?;
        steps.push((time, rps));
    }
    if steps.is_empty() {
        anyhow::bail!("at least one step is required");
    }
    Ok(steps)
}

pub fn parse_connection_policy(
    s: &str,
    persistent_ratio: f64,
    conn_lifetime: Option<&str>,
) -> Result<ConnectionPolicy> {
    match s.to_lowercase().as_str() {
        "keepalive" | "keep-alive" => Ok(ConnectionPolicy::KeepAlive),
        "always-new" | "new" => Ok(ConnectionPolicy::AlwaysNew),
        "no-reuse" => Ok(ConnectionPolicy::NoReuse),
        "mixed" => {
            if !(0.0..=1.0).contains(&persistent_ratio) {
                anyhow::bail!("--persistent-ratio must be between 0.0 and 1.0");
            }
            let lifetime = conn_lifetime
                .map(parse_distribution)
                .transpose()
                .context("invalid --conn-lifetime")?;
            Ok(ConnectionPolicy::Mixed {
                persistent_ratio,
                connection_lifetime: lifetime,
            })
        }
        other => anyhow::bail!(
            "unknown connection policy: {other} \
             (use 'keepalive', 'always-new', 'no-reuse', or 'mixed')"
        ),
    }
}

/// Parse a human-friendly bandwidth string into bits per second.
///
/// Accepts:
/// - "56k" or "56K" -> 56,000 bps
/// - "1m" or "1M" -> 1,000,000 bps
/// - "10m" -> 10,000,000 bps
/// - "1g" or "1G" -> 1,000,000,000 bps
/// - "56000" -> 56,000 bps (raw number)
/// - "1.5m" -> 1,500,000 bps (fractional)
pub fn parse_bandwidth(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        anyhow::bail!("empty bandwidth string");
    }

    let (num_str, multiplier) = if let Some(n) = s.strip_suffix(['k', 'K']) {
        (n, 1_000u64)
    } else if let Some(n) = s.strip_suffix("kbps") {
        (n, 1_000u64)
    } else if let Some(n) = s.strip_suffix(['m', 'M']) {
        (n, 1_000_000u64)
    } else if let Some(n) = s.strip_suffix("mbps") {
        (n, 1_000_000u64)
    } else if let Some(n) = s.strip_suffix(['g', 'G']) {
        (n, 1_000_000_000u64)
    } else if let Some(n) = s.strip_suffix("gbps") {
        (n, 1_000_000_000u64)
    } else {
        (s, 1u64)
    };

    let num: f64 = num_str
        .trim()
        .parse()
        .context(format!("invalid bandwidth number: '{num_str}'"))?;
    let bps = (num * multiplier as f64) as u64;
    if bps == 0 {
        anyhow::bail!("bandwidth must be > 0");
    }
    Ok(bps)
}

/// Format bandwidth in human-readable form.
pub fn format_bandwidth(bps: u64) -> String {
    if bps >= 1_000_000_000 {
        format!("{:.1} Gbps", bps as f64 / 1_000_000_000.0)
    } else if bps >= 1_000_000 {
        format!("{:.1} Mbps", bps as f64 / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{:.0} kbps", bps as f64 / 1_000.0)
    } else {
        format!("{bps} bps")
    }
}

/// Parse an HTTP version string from the CLI into an [`HttpVersion`] enum.
///
/// Accepted values: "1.1", "1", "http1" → Http1; "2", "h2" → Http2;
/// "2c", "h2c" → Http2c; "auto" → Auto.
pub fn parse_http_version(s: &str) -> Result<HttpVersion> {
    match s.to_lowercase().trim() {
        "1.1" | "1" | "http1" | "http/1.1" => Ok(HttpVersion::Http1),
        "2" | "h2" | "http2" | "http/2" => Ok(HttpVersion::Http2),
        "2c" | "h2c" | "http2c" => Ok(HttpVersion::Http2c),
        "auto" | "negotiate" => Ok(HttpVersion::Auto),
        other => anyhow::bail!(
            "unknown HTTP version: '{other}'. Use \"1.1\", \"2\", \"2c\", or \"auto\""
        ),
    }
}

/// Detect plugin type from file extension or explicit --plugin-type flag.
pub fn detect_plugin_type(path: &str, explicit: &str) -> Result<PluginType> {
    if explicit != "auto" {
        return match explicit.to_lowercase().as_str() {
            "hybrid" => Ok(PluginType::Hybrid),
            "lua" | "luajit" => Ok(PluginType::Lua),
            "wasm" => Ok(PluginType::Wasm),
            "rhai" => Ok(PluginType::Rhai),
            "js" | "v8" | "javascript" => Ok(PluginType::Js),
            other => {
                anyhow::bail!(
                    "unknown --plugin-type: {other} (use 'hybrid', 'lua', 'wasm', 'rhai', or 'js')"
                )
            }
        };
    }
    // Auto-detect from extension
    if path.ends_with(".wasm") {
        Ok(PluginType::Wasm)
    } else if path.ends_with(".lua") {
        Ok(PluginType::Lua)
    } else if path.ends_with(".rhai") {
        Ok(PluginType::Rhai)
    } else if path.ends_with(".js") {
        Ok(PluginType::Js)
    } else {
        anyhow::bail!("cannot auto-detect plugin type for '{path}'. Use --plugin-type to specify.")
    }
}

/// PID-specific arguments for building a rate config.
pub struct PidArgs<'a> {
    pub metric: &'a str,
    pub target: f64,
    pub kp: Option<f64>,
    pub ki: Option<f64>,
    pub kd: Option<f64>,
    pub min_rps: f64,
    pub max_rps: f64,
    pub constraints: &'a [String],
    pub autotune_duration: Duration,
}

/// Ramp-specific CLI arguments.
pub struct RampArgs {
    pub warmup_duration: Duration,
    pub latency_multiplier: f64,
    pub max_error_rate: f64,
    /// Floor applied to the observed baseline before multiplying (milliseconds).
    /// Prevents sub-millisecond services from getting thresholds tighter than
    /// the OS jitter envelope. Default: 2.0ms.
    pub baseline_floor_ms: f64,
}

/// Adaptive-mode shortcut arguments for common use cases.
#[derive(Default)]
pub struct AdaptiveShortcutArgs {
    /// --latency-limit: Threshold constraint on p99 latency (milliseconds).
    /// Creates a Threshold constraint that backs off when latency exceeds this value.
    pub latency_limit_ms: Option<f64>,
    /// --error-rate-limit: Threshold constraint on error rate (percentage).
    pub error_rate_limit_pct: Option<f64>,
    /// --latency-setpoint: PID setpoint tracking for p99 latency (milliseconds).
    /// Adjusts rate to maintain latency at this target.
    pub latency_setpoint_ms: Option<f64>,
    /// --rate-config: Load full Adaptive config from a JSON/TOML file.
    pub config_file: Option<String>,
}

pub fn build_rate_config(
    rate_mode: &str,
    rps: f64,
    steps: Option<&str>,
    pid: &PidArgs<'_>,
    ramp: &RampArgs,
    adaptive: &AdaptiveShortcutArgs,
) -> Result<RateConfig> {
    match rate_mode.to_lowercase().as_str() {
        "static" | "const" => Ok(RateConfig::Static { rps }),
        "step" => {
            let steps_str = steps.context("--steps required for step rate mode")?;
            let steps = parse_steps(steps_str)?;
            Ok(RateConfig::Step { steps })
        }
        "pid" => {
            anyhow::bail!(
                "rate mode 'pid' has been replaced. Use --rate-mode adaptive with \
                 --pid-constraint flags, or see docs for equivalent config."
            )
        }
        "ramp" => {
            anyhow::bail!(
                "rate mode 'ramp' has been replaced. Use --rate-mode adaptive, \
                 or see docs for equivalent config."
            )
        }
        "adaptive" => {
            // If --rate-config is specified, load the full Adaptive config from file.
            if let Some(ref path) = adaptive.config_file {
                let contents = std::fs::read_to_string(path)
                    .with_context(|| format!("failed to read rate config file '{path}'"))?;
                let config: RateConfig = serde_json::from_str(&contents)
                    .with_context(|| format!("failed to parse JSON rate config from '{path}'"))?;
                return Ok(config);
            }

            // Build from shortcut flags + defaults.
            // The bounds win over `--rps`, which also has a default.
            let warmup_rps = rps.clamp(1.0, 100.0).max(pid.min_rps).min(pid.max_rps);
            let mut constraints: Vec<ConstraintConfig> = Vec::new();

            // Safety constraints (always present).
            constraints.push(ConstraintConfig::Threshold(ThresholdConstraintConfig {
                id: "timeout".into(),
                metric: MetricRef::Internal(InternalMetric::TimeoutFraction),
                smoother: None,
                class_override: Some(ConstraintClassConfig::Catastrophic),
                threshold_source: ThresholdSource::Absolute { threshold: 0.01 },
                persistence: 1,
                self_caused_cap: None,
                backoff: None,
            }));
            constraints.push(ConstraintConfig::Threshold(ThresholdConstraintConfig {
                id: "inflight".into(),
                metric: MetricRef::Internal(InternalMetric::InFlightDropFraction),
                smoother: None,
                class_override: Some(ConstraintClassConfig::Catastrophic),
                threshold_source: ThresholdSource::Absolute { threshold: 0.01 },
                persistence: 1,
                self_caused_cap: None,
                backoff: None,
            }));

            // --latency-limit: absolute p99 threshold (don't exceed this).
            if let Some(limit_ms) = adaptive.latency_limit_ms {
                constraints.push(ConstraintConfig::Threshold(ThresholdConstraintConfig {
                    id: "latency".into(),
                    metric: MetricRef::Internal(InternalMetric::LatencyP99),
                    smoother: None,
                    class_override: None,
                    threshold_source: ThresholdSource::Absolute {
                        threshold: limit_ms,
                    },
                    persistence: 2,
                    self_caused_cap: Some(1.5),
                    backoff: None,
                }));
            } else if adaptive.latency_setpoint_ms.is_none() {
                // Default: latency from baseline (like old ramp mode).
                constraints.push(ConstraintConfig::Threshold(ThresholdConstraintConfig {
                    id: "latency".into(),
                    metric: MetricRef::Internal(InternalMetric::LatencyP99),
                    smoother: None,
                    class_override: None,
                    threshold_source: ThresholdSource::FromBaseline {
                        threshold_from_baseline: BaselineMultiplier {
                            multiplier: ramp.latency_multiplier,
                            baseline_floor_ms: ramp.baseline_floor_ms,
                        },
                    },
                    persistence: 2,
                    self_caused_cap: Some(1.5),
                    backoff: None,
                }));
            }

            // --latency-setpoint: PID tracking (maintain this latency precisely).
            if let Some(setpoint_ms) = adaptive.latency_setpoint_ms {
                constraints.push(ConstraintConfig::Setpoint(SetpointConstraintConfig {
                    id: "latency_setpoint".into(),
                    metric: MetricRef::Internal(InternalMetric::LatencyP99),
                    smoother: None,
                    target: setpoint_ms,
                    gains: GainsConfig::Auto {
                        autotune_duration: pid.autotune_duration,
                        smoothing: 0.3,
                    },
                }));
            }

            // --error-rate-limit: error rate threshold (percentage).
            let error_threshold = adaptive.error_rate_limit_pct.unwrap_or(ramp.max_error_rate);
            constraints.push(ConstraintConfig::Threshold(ThresholdConstraintConfig {
                id: "error_rate".into(),
                metric: MetricRef::Internal(InternalMetric::ErrorRate),
                smoother: None,
                class_override: None,
                threshold_source: ThresholdSource::Absolute {
                    threshold: error_threshold,
                },
                persistence: 1,
                self_caused_cap: None,
                backoff: None,
            }));

            Ok(RateConfig::Adaptive {
                bounds: BoundsConfig {
                    min_rps: pid.min_rps,
                    max_rps: pid.max_rps,
                },
                warmup: Some(WarmupConfig {
                    rps: warmup_rps,
                    duration: ramp.warmup_duration,
                }),
                initial_rps: None,
                constraints,
                increase: None,
                cooldown: None,
                floor: None,
                rate_change_limits: None,
            })
        }
        other => {
            anyhow::bail!(
                "unknown rate mode: {other} (use 'static', 'step', 'pid', 'ramp', or 'adaptive')"
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Multi-protocol support
// ---------------------------------------------------------------------------

/// The flags that describe TCP, UDP and DNS requests.
pub struct ProtocolArgs<'a> {
    pub payload: Option<&'a str>,
    pub payload_hex: Option<&'a str>,
    pub payload_file: Option<&'a str>,
    pub framing: &'a str,
    /// `None` where the command has no `--delimiter` flag.
    pub delimiter: Option<&'a str>,
    pub no_response: bool,
    pub mode: &'a str,
    pub request_size: Option<&'a str>,
    pub response_size: Option<&'a str>,
    pub latency_us: Option<u32>,
    pub error_rate: Option<u32>,
    pub dns_domains: Option<&'a str>,
    pub dns_query_type: &'a str,
    /// `None` where the command does not have these flags.
    pub udp: Option<&'a UdpArgs>,
}

/// The flags that control how UDP replies are waited for.
#[derive(Debug, Clone, clap::Args)]
pub struct UdpArgs {
    /// How UDP replies are matched to requests: "raw" (default; one socket per
    /// request in flight) or "sequenced" (datagrams start with an 8-byte
    /// sequence number that the server has to return, e.g. an echo server)
    #[arg(long, default_value = "raw")]
    pub udp_matching: UdpMatching,

    /// Maximum number of UDP sockets per core with raw matching
    /// (default: the core's share of half the open files limit, up to 4096)
    #[arg(long, value_name = "N")]
    pub udp_max_sockets: Option<usize>,

    /// Once all UDP sockets are taken, requests may be given up when they have
    /// waited this long for a reply (e.g. "500ms")
    #[arg(long, value_name = "DURATION", default_value = "1s", value_parser = parse_duration)]
    pub udp_loss_timeout: Duration,
}

/// `--timeout`, or the default of the protocol implied by the first target.
pub fn request_timeout(timeout: Option<&str>, targets: &[String]) -> Result<Duration> {
    match timeout {
        Some(timeout) => parse_duration(timeout).context("invalid --timeout"),
        None => Ok(implied_protocol(targets).default_request_timeout()),
    }
}

fn implied_protocol(targets: &[String]) -> Protocol {
    targets
        .first()
        .map_or(Protocol::Http, |t| Protocol::from_target(t))
}

/// Build the protocol options for the protocol implied by the first target's
/// scheme. `None` means HTTP.
pub fn build_protocol_config(
    targets: &[String],
    args: &ProtocolArgs<'_>,
) -> Result<Option<ProtocolConfig>> {
    let protocol = implied_protocol(targets);
    let payload = || resolve_payload(args.payload, args.payload_hex, args.payload_file);
    Ok(match protocol {
        Protocol::Http => None,
        Protocol::Tcp => Some(ProtocolConfig::Tcp(build_tcp_config(payload()?, args)?)),
        Protocol::Udp => {
            let mut udp = UdpProtocolConfig {
                payload: payload()?,
                expect_response: !args.no_response,
                ..Default::default()
            };
            if let Some(args) = args.udp {
                udp.matching = args.udp_matching;
                udp.max_sockets = args.udp_max_sockets;
                udp.loss_timeout = args.udp_loss_timeout;
            }
            Some(ProtocolConfig::Udp(udp))
        }
        Protocol::Dns => Some(ProtocolConfig::Dns(DnsProtocolConfig {
            domains: split_list(args.dns_domains.unwrap_or("example.com")),
            query_type: args
                .dns_query_type
                .parse()
                .context("invalid --dns-query-type")?,
            recursion: true,
        })),
        Protocol::Redis => Some(ProtocolConfig::Redis(RedisProtocolConfig::default())),
    })
}

fn build_tcp_config(payload: Vec<u8>, args: &ProtocolArgs<'_>) -> Result<TcpProtocolConfig> {
    let mode: TcpTestMode = args.mode.parse().context("invalid --mode")?;
    let framing = match (args.framing, args.delimiter) {
        ("delimiter", Some(text)) => {
            TcpFraming::Delimiter(unescape_bytes(text).context("invalid --delimiter")?)
        }
        (text, _) => text.parse().context("invalid --framing")?,
    };
    let request_size = match args.request_size {
        Some(s) => parse_distribution(s).context("invalid --request-size")?,
        // Echo mode sends the payload as is and ignores the size.
        None if mode == TcpTestMode::Echo => {
            ValueDistribution::Fixed(u16::try_from(payload.len()).unwrap_or(u16::MAX))
        }
        None => ValueDistribution::Fixed(u16::try_from(payload.len()).with_context(|| {
            format!(
                "payload is {} bytes, --mode {mode} allows at most {}",
                payload.len(),
                u16::MAX
            )
        })?),
    };
    let response_size = match (args.response_size, &request_size) {
        (Some(s), _) => parse_distribution(s).context("invalid --response-size")?,
        (None, ValueDistribution::Fixed(n)) => ValueDistribution::Fixed(u32::from(*n)),
        (None, _) => ValueDistribution::Fixed(
            u32::try_from(payload.len()).context("payload is larger than 4 GiB")?,
        ),
    };
    Ok(TcpProtocolConfig {
        mode,
        payload,
        framing,
        request_size,
        response_size,
        expect_response: !args.no_response,
        latency_us: args.latency_us,
        error_rate: args.error_rate,
    })
}

/// The options that select a plugin and what it may use.
#[derive(clap::Args)]
pub struct PluginArgs {
    /// Path to a plugin script (.lua, .rhai, .js) or WASM module (.wasm).
    /// The plugin generates the requests.
    #[arg(long)]
    pub plugin: Option<String>,

    /// Plugin type: "hybrid" (Lua configuration, native generator),
    /// "lua" (Lua per request), "wasm" (WASM per request),
    /// "rhai" (Rhai per request), or "js" (V8 JavaScript, requires --features v8).
    /// Auto-detected from file extension if omitted.
    #[arg(long, default_value = "auto")]
    pub plugin_type: String,

    /// Time that loading the plugin and its init function may take, at most 60s
    #[arg(long, default_value = "10s", requires = "plugin")]
    pub plugin_load_timeout: String,

    /// Time that a single call of a plugin function may take, at most 10s.
    /// A request whose generation takes longer is not sent.
    #[arg(long, default_value = "1s", requires = "plugin")]
    pub plugin_call_timeout: String,

    /// Memory in MiB for each instance of the plugin (one per core), 16 to 2048
    #[arg(long, default_value_t = 128, requires = "plugin")]
    pub plugin_memory: u32,
}

impl PluginArgs {
    /// Read the plugin into the form that is embedded in the configuration.
    pub fn load(&self) -> Result<Option<PluginConfig>> {
        let Some(path) = &self.plugin else {
            return Ok(None);
        };
        let limits = PluginLimits {
            load_timeout_ms: parse_millis("--plugin-load-timeout", &self.plugin_load_timeout)?,
            call_timeout_ms: parse_millis("--plugin-call-timeout", &self.plugin_call_timeout)?,
            memory_mb: self.plugin_memory,
        };
        load_plugin(path, &self.plugin_type, limits).map(Some)
    }
}

pub fn parse_millis(option: &str, value: &str) -> Result<u64> {
    let duration = parse_duration(value).context(format!("invalid {option}"))?;
    Ok(u64::try_from(duration.as_millis())?)
}

fn load_plugin(path: &str, explicit_type: &str, limits: PluginLimits) -> Result<PluginConfig> {
    let plugin_type = detect_plugin_type(path, explicit_type)?;
    let source = std::fs::read(path).context(format!("failed to read plugin: {path}"))?;
    tracing::info!(plugin = %path, ?plugin_type, size = source.len(), "loaded plugin");
    Ok(PluginConfig {
        plugin_type,
        source,
        limits,
    })
}

/// Resolve payload from --payload, --payload-hex, or --payload-file flags.
pub fn resolve_payload(
    text: Option<&str>,
    hex: Option<&str>,
    file: Option<&str>,
) -> Result<Vec<u8>> {
    if let Some(t) = text {
        // Unescape common sequences
        let unescaped = t
            .replace("\\r", "\r")
            .replace("\\n", "\n")
            .replace("\\t", "\t");
        Ok(unescaped.into_bytes())
    } else if let Some(h) = hex {
        decode_hex(h).context("invalid --payload-hex")
    } else if let Some(path) = file {
        std::fs::read(path).context(format!("failed to read payload file: {path}"))
    } else {
        Ok(Vec::new())
    }
}

/// Parse --response-signal flags into ResponseSignalConfig.
///
/// Format: "Header-Name" or "Header-Name:aggregation"
/// where aggregation is "mean" (default), "max", or "last".
pub fn parse_response_signals(signals: &[String]) -> Result<Vec<ResponseSignalConfig>> {
    signals
        .iter()
        .map(|s| {
            let (header, agg) = if let Some((h, a)) = s.rsplit_once(':') {
                let aggregation = match a.to_lowercase().as_str() {
                    "mean" => SignalAggregation::Mean,
                    "max" => SignalAggregation::Max,
                    "last" => SignalAggregation::Last,
                    other => {
                        anyhow::bail!("unknown aggregation '{other}', expected: mean, max, last")
                    }
                };
                (h.to_string(), aggregation)
            } else {
                (s.clone(), SignalAggregation::Mean)
            };
            Ok(ResponseSignalConfig {
                header,
                signal_name: None,
                aggregation: agg,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::CountDistribution;

    #[test]
    fn plugin_types() {
        for (path, explicit, expected) in [
            ("a.lua", "auto", PluginType::Lua),
            ("a.lua", "hybrid", PluginType::Hybrid),
            ("a.wasm", "auto", PluginType::Wasm),
            ("a.rhai", "auto", PluginType::Rhai),
            ("a.txt", "rhai", PluginType::Rhai),
            ("a.js", "auto", PluginType::Js),
            ("a.txt", "JS", PluginType::Js),
        ] {
            let detected = detect_plugin_type(path, explicit).unwrap();
            assert_eq!(detected, expected, "{path} {explicit}");
        }
        assert!(detect_plugin_type("a.txt", "auto").is_err());
        assert!(detect_plugin_type("a.lua", "ruby").is_err());
    }

    #[test]
    fn default_timeout_depends_on_the_protocol() {
        let timeout = |explicit, target: &str| {
            let timeout = request_timeout(explicit, &[target.into()]);
            timeout.unwrap().as_secs()
        };
        assert_eq!(timeout(None, "http://localhost"), 30);
        assert_eq!(timeout(None, "redis://localhost"), 30);
        assert_eq!(timeout(None, "udp://localhost:1"), 5);
        assert_eq!(timeout(None, "dns://localhost:1"), 5);
        assert_eq!(timeout(Some("30s"), "udp://localhost:1"), 30);
        assert!(request_timeout(Some("soon"), &[]).is_err());
    }

    #[test]
    fn parse_header_valid() {
        let (name, value) = parse_header("Content-Type: application/json").unwrap();
        assert_eq!(name, "Content-Type");
        assert_eq!(value, "application/json");
    }

    #[test]
    fn parse_header_invalid() {
        assert!(parse_header("no-colon-here").is_err());
    }

    #[test]
    fn parse_scheduler_variants() {
        assert!(matches!(
            parse_scheduler("constant").unwrap(),
            SchedulerConfig::ConstantRate
        ));
        assert!(matches!(
            parse_scheduler("poisson").unwrap(),
            SchedulerConfig::Poisson { .. }
        ));
        assert!(parse_scheduler("invalid").is_err());
    }

    #[test]
    fn parse_steps_valid() {
        let steps = parse_steps("0s:100,5s:500,10s:200").unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0], (Duration::from_secs(0), 100.0));
        assert_eq!(steps[1], (Duration::from_secs(5), 500.0));
        assert_eq!(steps[2], (Duration::from_secs(10), 200.0));
    }

    #[test]
    fn parse_steps_with_ms() {
        let steps = parse_steps("0s:50, 500ms:200").unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].0, Duration::from_millis(500));
    }

    #[test]
    fn parse_steps_invalid() {
        assert!(parse_steps("not-a-step").is_err());
        assert!(parse_steps("").is_err());
    }

    #[test]
    fn parse_target_metric_variants() {
        assert!(matches!(
            parse_target_metric("latency-p99").unwrap(),
            TargetMetric::LatencyP99
        ));
        assert!(matches!(
            parse_target_metric("p50").unwrap(),
            TargetMetric::LatencyP50
        ));
        assert!(matches!(
            parse_target_metric("error-rate").unwrap(),
            TargetMetric::ErrorRate
        ));
        assert!(parse_target_metric("bogus").is_err());
    }

    #[test]
    fn build_static_rate() {
        let rate = build_rate_config(
            "static",
            500.0,
            None,
            &PidArgs {
                metric: "p99",
                target: 200.0,
                kp: None,
                ki: None,
                kd: None,
                min_rps: 10.0,
                max_rps: 10000.0,
                constraints: &[],
                autotune_duration: Duration::from_secs(3),
            },
            &RampArgs {
                warmup_duration: Duration::from_secs(10),
                latency_multiplier: 3.0,
                max_error_rate: 5.0,
                baseline_floor_ms: 4.0,
            },
            &AdaptiveShortcutArgs::default(),
        )
        .unwrap();
        assert!(matches!(rate, RateConfig::Static { rps } if rps == 500.0));
    }

    #[test]
    fn build_step_rate() {
        let rate = build_rate_config(
            "step",
            0.0,
            Some("0s:100,5s:500"),
            &PidArgs {
                metric: "p99",
                target: 200.0,
                kp: None,
                ki: None,
                kd: None,
                min_rps: 10.0,
                max_rps: 10000.0,
                constraints: &[],
                autotune_duration: Duration::from_secs(3),
            },
            &RampArgs {
                warmup_duration: Duration::from_secs(10),
                latency_multiplier: 3.0,
                max_error_rate: 5.0,
                baseline_floor_ms: 4.0,
            },
            &AdaptiveShortcutArgs::default(),
        )
        .unwrap();
        assert!(matches!(rate, RateConfig::Step { steps } if steps.len() == 2));
    }

    #[test]
    fn build_step_rate_requires_steps() {
        let result = build_rate_config(
            "step",
            0.0,
            None,
            &PidArgs {
                metric: "p99",
                target: 200.0,
                kp: None,
                ki: None,
                kd: None,
                min_rps: 10.0,
                max_rps: 10000.0,
                constraints: &[],
                autotune_duration: Duration::from_secs(3),
            },
            &RampArgs {
                warmup_duration: Duration::from_secs(10),
                latency_multiplier: 3.0,
                max_error_rate: 5.0,
                baseline_floor_ms: 4.0,
            },
            &AdaptiveShortcutArgs::default(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn adaptive_shortcuts_give_a_valid_config_within_the_bounds() {
        for (rps, min_rps, max_rps, warmup) in [
            (100.0, 10.0, 10_000.0, 100.0),
            (5.0, 10.0, 10_000.0, 10.0),
            (100.0, 10.0, 50.0, 50.0),
            (100.0, 0.0, 1000.0, 100.0),
        ] {
            let config = build_rate_config(
                "adaptive",
                rps,
                None,
                &PidArgs {
                    metric: "latency-p99",
                    target: 200.0,
                    kp: None,
                    ki: None,
                    kd: None,
                    min_rps,
                    max_rps,
                    constraints: &[],
                    autotune_duration: Duration::from_secs(3),
                },
                &RampArgs {
                    warmup_duration: Duration::from_secs(10),
                    latency_multiplier: 3.0,
                    max_error_rate: 5.0,
                    baseline_floor_ms: 4.0,
                },
                &AdaptiveShortcutArgs::default(),
            )
            .unwrap();
            config.validate().unwrap();
            assert_eq!(config.initial_rps(), warmup);
        }
    }

    #[test]
    fn build_pid_rate_mode_returns_error() {
        let result = build_rate_config(
            "pid",
            500.0,
            None,
            &PidArgs {
                metric: "latency-p99",
                target: 200.0,
                kp: Some(0.1),
                ki: Some(0.01),
                kd: Some(0.05),
                min_rps: 10.0,
                max_rps: 10000.0,
                constraints: &[],
                autotune_duration: Duration::from_secs(3),
            },
            &RampArgs {
                warmup_duration: Duration::from_secs(10),
                latency_multiplier: 3.0,
                max_error_rate: 5.0,
                baseline_floor_ms: 4.0,
            },
            &AdaptiveShortcutArgs::default(),
        );
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("replaced"),
            "error should mention replacement: {err}"
        );
    }

    #[test]
    fn build_ramp_rate_mode_returns_error() {
        let result = build_rate_config(
            "ramp",
            100.0,
            None,
            &PidArgs {
                metric: "latency-p99",
                target: 200.0,
                kp: None,
                ki: None,
                kd: None,
                min_rps: 10.0,
                max_rps: 10000.0,
                constraints: &[],
                autotune_duration: Duration::from_secs(3),
            },
            &RampArgs {
                warmup_duration: Duration::from_secs(10),
                latency_multiplier: 3.0,
                max_error_rate: 5.0,
                baseline_floor_ms: 4.0,
            },
            &AdaptiveShortcutArgs::default(),
        );
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("replaced"),
            "error should mention replacement: {err}"
        );
    }

    #[test]
    fn build_adaptive_rate() {
        let rate = build_rate_config(
            "adaptive",
            100.0,
            None,
            &PidArgs {
                metric: "latency-p99",
                target: 200.0,
                kp: None,
                ki: None,
                kd: None,
                min_rps: 10.0,
                max_rps: 50000.0,
                constraints: &[],
                autotune_duration: Duration::from_secs(3),
            },
            &RampArgs {
                warmup_duration: Duration::from_secs(10),
                latency_multiplier: 3.0,
                max_error_rate: 5.0,
                baseline_floor_ms: 4.0,
            },
            &AdaptiveShortcutArgs::default(),
        )
        .unwrap();
        match rate {
            RateConfig::Adaptive {
                bounds,
                warmup,
                constraints,
                ..
            } => {
                assert_eq!(bounds.min_rps, 10.0);
                assert_eq!(bounds.max_rps, 50000.0);
                assert!(warmup.is_some());
                assert_eq!(constraints.len(), 4); // timeout, inflight, latency, error_rate
            }
            _ => panic!("expected Adaptive"),
        }
    }

    #[test]
    fn parse_pid_constraint_valid() {
        let c = parse_pid_constraint("latency-p99 < 500").unwrap();
        assert!(matches!(c.metric, TargetMetric::LatencyP99));
        assert_eq!(c.limit, 500.0);
    }

    #[test]
    fn parse_pid_constraint_external() {
        let c = parse_pid_constraint("external:load < 80").unwrap();
        match &c.metric {
            TargetMetric::External { name } => assert_eq!(name, "load"),
            _ => panic!("expected External"),
        }
        assert_eq!(c.limit, 80.0);
    }

    #[test]
    fn parse_pid_constraint_invalid() {
        assert!(parse_pid_constraint("no-operator").is_err());
    }

    #[test]
    fn parse_target_metric_external() {
        let m = parse_target_metric("external:load").unwrap();
        assert!(matches!(m, TargetMetric::External { name } if name == "load"));
    }

    #[test]
    fn parse_connection_policy_variants() {
        assert!(matches!(
            parse_connection_policy("keepalive", 0.7, None).unwrap(),
            ConnectionPolicy::KeepAlive
        ));
        assert!(matches!(
            parse_connection_policy("always-new", 0.7, None).unwrap(),
            ConnectionPolicy::AlwaysNew
        ));
        let mixed = parse_connection_policy("mixed", 0.7, Some("fixed:100")).unwrap();
        match mixed {
            ConnectionPolicy::Mixed {
                persistent_ratio,
                connection_lifetime,
            } => {
                assert!((persistent_ratio - 0.7).abs() < 0.01);
                assert!(matches!(
                    connection_lifetime,
                    Some(CountDistribution::Fixed(100))
                ));
            }
            _ => panic!("expected Mixed"),
        }
    }

    fn protocol_args() -> ProtocolArgs<'static> {
        ProtocolArgs {
            payload: None,
            payload_hex: None,
            payload_file: None,
            framing: "raw",
            delimiter: Some("\\r\\n"),
            no_response: false,
            mode: "echo",
            request_size: None,
            response_size: None,
            latency_us: None,
            error_rate: None,
            dns_domains: None,
            dns_query_type: "A",
            udp: None,
        }
    }

    fn build(target: &str, args: ProtocolArgs<'_>) -> Result<Option<ProtocolConfig>> {
        build_protocol_config(&[target.to_string()], &args)
    }

    fn build_tcp(args: ProtocolArgs<'_>) -> Result<TcpProtocolConfig> {
        match build("tcp://a:1", args)? {
            Some(ProtocolConfig::Tcp(tcp)) => Ok(tcp),
            other => panic!("expected TCP, got {other:?}"),
        }
    }

    #[test]
    fn protocol_follows_the_target_scheme() {
        assert!(build("http://a", protocol_args()).unwrap().is_none());
        for scheme in ["tcp", "udp", "dns", "redis"] {
            let config = build(&format!("{scheme}://a:1"), protocol_args()).unwrap();
            assert_eq!(config.unwrap().kind().name(), scheme);
        }
    }

    #[test]
    fn tcp_flags() {
        let tcp = build_tcp(ProtocolArgs {
            payload_hex: Some("00 ff"),
            framing: "delimiter",
            delimiter: Some("\\x00"),
            mode: "crr",
            no_response: true,
            latency_us: Some(7),
            ..protocol_args()
        })
        .unwrap();
        assert_eq!(tcp.payload, [0, 0xff]);
        assert_eq!(tcp.framing, TcpFraming::Delimiter(vec![0]));
        assert_eq!(tcp.mode, TcpTestMode::CRR);
        assert_eq!(tcp.request_size, ValueDistribution::Fixed(2));
        assert_eq!(tcp.response_size, ValueDistribution::Fixed(2));
        assert!(!tcp.expect_response);
        assert_eq!(tcp.latency_us, Some(7));
    }

    #[test]
    fn bad_protocol_flags_are_errors() {
        let odd_hex = ProtocolArgs {
            payload_hex: Some("abc"),
            ..protocol_args()
        };
        assert!(build_tcp(odd_hex).is_err());
        let not_ascii = ProtocolArgs {
            payload_hex: Some("\u{e9}\u{e9}"),
            ..protocol_args()
        };
        assert!(build_tcp(not_ascii).is_err());
        let mode = ProtocolArgs {
            mode: "ech",
            ..protocol_args()
        };
        assert!(build_tcp(mode).is_err());
        let framing = ProtocolArgs {
            framing: "length-prefix:3",
            ..protocol_args()
        };
        assert!(build_tcp(framing).is_err());
        let query_type = ProtocolArgs {
            dns_query_type: "AAAAA",
            ..protocol_args()
        };
        assert!(build("dns://a:53", query_type).is_err());
    }

    #[test]
    fn default_request_size_does_not_wrap() {
        let big = "x".repeat(70_000);
        let args = |mode| ProtocolArgs {
            payload: Some(&big),
            mode,
            ..protocol_args()
        };
        assert!(build_tcp(args("rr")).is_err());
        assert_eq!(build_tcp(args("echo")).unwrap().payload.len(), 70_000);
    }
}
