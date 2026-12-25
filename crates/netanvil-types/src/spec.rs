//! A test as people describe it.
//!
//! [`TestSpec`] is the JSON body of `POST /tests` on a leader daemon, and what the
//! command line is translated to. It has everything that a [`TestConfig`] has,
//! but durations are text (`"60s"`, `"5m"`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{
    without_values, BoundsConfig, ConnectionConfig, ConnectionPolicy, ConstraintConfig,
    CooldownPolicyConfig, DnsMode, EventLogOutput, FloorPolicyConfig, GainsConfig, HttpVersion,
    InFlightCap, IncreasePolicyConfig, PluginConfig, ProtocolConfig, RateChangeLimitsConfig,
    RateConfig, RedisProtocolConfig, RequestBody, ResponseSignalConfig, SchedulerConfig,
    SetpointConstraintConfig, TestConfig, TlsClientConfig, WarmupConfig,
};
use crate::criteria::Criterion;
use crate::parse::{format_duration, parse_duration};
use crate::signal::MetricsSource;
use crate::target::has_credentials;

// ---------------------------------------------------------------------------
// TestSpec
// ---------------------------------------------------------------------------

/// Everything about a test. See `docs/architecture.md`, "Test options", for how
/// it relates to the other forms.
///
/// A leader daemon stores it on disk, without its
/// [secrets](Self::withhold_secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestSpec {
    /// Target URL(s) or addresses.
    pub targets: Vec<String>,

    /// HTTP method. Default: "GET".
    #[serde(default = "default_method")]
    pub method: String,

    /// Test duration as a human-readable string (e.g., "60s", "5m").
    pub duration: String,

    /// Rate configuration (same variants as `RateConfig`).
    pub rate: RateSpecConfig,

    /// Request headers.
    #[serde(default)]
    pub headers: Vec<(String, String)>,

    /// Body of every HTTP request: text, or `{"base64": "..."}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<RequestBody>,

    /// Number of worker cores per agent (0 = auto-detect).
    #[serde(default)]
    pub num_cores: usize,

    /// Per-request timeout as a human-readable string. Default: "5s" for UDP
    /// and DNS, whose datagrams can get lost, otherwise "30s".
    #[serde(default)]
    pub timeout: Option<String>,

    /// HTTP status codes >= this threshold count as errors. Default: 400.
    #[serde(default = "default_error_threshold")]
    pub error_status_threshold: u16,

    /// Scheduler type.
    #[serde(default)]
    pub scheduler: SchedulerConfig,

    /// HTTP version selection.
    #[serde(default)]
    pub http_version: HttpVersion,

    /// Protocol-specific configuration (TCP/UDP/DNS/Redis).
    #[serde(default)]
    pub protocol: Option<ProtocolConfig>,

    /// Plugin configuration.
    #[serde(default)]
    pub plugin: Option<PluginConfig>,

    /// Connection policy.
    #[serde(default)]
    pub connection_policy: Option<ConnectionPolicy>,

    /// External metrics URL for PID controllers.
    #[serde(default)]
    pub external_metrics_url: Option<String>,

    /// External metrics field name.
    #[serde(default)]
    pub external_metrics_field: Option<String>,

    /// Response headers to extract as signals for the rate controller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_signal_headers: Vec<ResponseSignalConfig>,

    /// Stop after this many total requests, at least 1.
    #[serde(default)]
    pub max_requests: Option<u64>,

    /// Stop after this many errors, at least 1.
    #[serde(default)]
    pub autostop_threshold: Option<u64>,

    /// How long to wait for outstanding requests at the end of the test, as a
    /// human-readable string. Default: the request timeout, at most 10 seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_timeout: Option<String>,

    /// Limit on outstanding requests per core: a number, "auto" or "unlimited".
    #[serde(default)]
    pub max_in_flight: InFlightCap,

    /// Fraction of TCP reads to sample for health observation (0.0–1.0).
    #[serde(default)]
    pub health_sample_rate: f64,

    /// Record the decisions of the rate controller (JSONL) in a new file with
    /// this name, in the directory that the leader has for such files.
    #[serde(default)]
    pub control_trace: Option<String>,

    /// How often the rate is adjusted, "1s" to "60s". Default: "3s".
    #[serde(default = "default_control_interval")]
    pub control_interval: String,

    /// Time at the beginning that does not count towards the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_duration: Option<String>,

    /// Stop after this many refused or failed connections, at least 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusestop_threshold: Option<u64>,

    /// Stop after this many bytes were received, at least 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bytes: Option<u64>,

    /// Whether to wait for outstanding requests at the end. Default: true.
    #[serde(default = "default_true")]
    pub graceful_shutdown: bool,

    /// Whether workers may poll shortly before a request is due, so that it
    /// starts on time. Default: true.
    #[serde(default = "default_true")]
    pub spin: bool,

    /// Connections per core and target. 0: unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<usize>,

    /// Limit on opening an HTTP connection. Default: "5s".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout: Option<String>,

    /// Which addresses of an HTTP target to use.
    #[serde(
        default,
        deserialize_with = "without_values::dns_mode",
        skip_serializing_if = "Option::is_none"
    )]
    pub dns_mode: Option<DnsMode>,

    /// Whether to open connections with TCP Fast Open. Default: false.
    #[serde(default)]
    pub tcp_fast_open: bool,

    /// Limit on receiving from HTTP targets, in bits per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_limit_bps: Option<u64>,

    /// TLS settings for https:// targets. Certificates and keys have to be given
    /// as PEM text.
    #[serde(
        default,
        deserialize_with = "without_values::tls_client",
        skip_serializing_if = "Option::is_none"
    )]
    pub tls_client: Option<TlsClientConfig>,

    /// Response headers whose values are counted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracked_response_headers: Vec<String>,

    /// Compare response bodies with their Content-MD5 header.
    #[serde(default)]
    pub md5_check_enabled: bool,

    /// Log every request (Arrow IPC) in a new directory with this name, in the
    /// directory that each agent has for such files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_log: Option<EventLogOutput>,

    /// What the result has to be like for the test to pass, for example
    /// `"latency-p99 < 200"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub criteria: Vec<Criterion>,
}

impl Default for TestSpec {
    /// The same defaults as in JSON.
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            method: default_method(),
            duration: "10s".into(),
            rate: RateSpecConfig::Static { rps: 100.0 },
            headers: Vec::new(),
            body: None,
            num_cores: 0,
            timeout: None,
            error_status_threshold: default_error_threshold(),
            scheduler: SchedulerConfig::default(),
            http_version: HttpVersion::default(),
            protocol: None,
            plugin: None,
            connection_policy: None,
            external_metrics_url: None,
            external_metrics_field: None,
            response_signal_headers: Vec::new(),
            max_requests: None,
            autostop_threshold: None,
            drain_timeout: None,
            max_in_flight: InFlightCap::default(),
            health_sample_rate: 0.0,
            control_trace: None,
            control_interval: default_control_interval(),
            warmup_duration: None,
            refusestop_threshold: None,
            target_bytes: None,
            graceful_shutdown: true,
            spin: true,
            max_connections: None,
            connect_timeout: None,
            dns_mode: None,
            tcp_fast_open: false,
            bandwidth_limit_bps: None,
            tls_client: None,
            tracked_response_headers: Vec::new(),
            md5_check_enabled: false,
            event_log: None,
            criteria: Vec::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_control_interval() -> String {
    "3s".into()
}

fn default_method() -> String {
    "GET".into()
}

fn default_error_threshold() -> u16 {
    400
}

/// Rate configuration with human-readable duration strings.
///
/// Mirrors `RateConfig` but uses `String` for durations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
// One exists per submitted test, so its size does not matter.
#[allow(clippy::large_enum_variant)]
pub enum RateSpecConfig {
    Static {
        rps: f64,
    },
    Step {
        /// Vec of ("offset_string", rps).
        steps: Vec<(String, f64)>,
    },
    Adaptive {
        bounds: BoundsConfig,
        #[serde(default)]
        warmup: Option<WarmupSpecConfig>,
        #[serde(default)]
        initial_rps: Option<f64>,
        constraints: Vec<ConstraintSpecConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        increase: Option<IncreasePolicyConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cooldown: Option<CooldownSpecConfig>,
        /// Omitted: the default floor. `null`: no floor.
        #[serde(
            default,
            deserialize_with = "floor_or_disabled",
            skip_serializing_if = "Option::is_none"
        )]
        floor: Option<FloorSpecConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate_change_limits: Option<RateChangeLimitsConfig>,
    },
}

/// [`CooldownPolicyConfig`] with a human-readable duration string.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CooldownSpecConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ticks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_delay: Option<String>,
}

/// [`FloorPolicyConfig`] with a human-readable duration string.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloorSpecConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
}

/// Only called when the field is present, so `None` here is an explicit `null`.
fn floor_or_disabled<'de, D>(de: D) -> Result<Option<FloorSpecConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let floor = Option::<FloorSpecConfig>::deserialize(de)?;
    Ok(Some(floor.unwrap_or(FloorSpecConfig {
        fraction: Some(FloorPolicyConfig::disabled().fraction),
        window: None,
    })))
}

/// Warmup configuration with human-readable duration string.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmupSpecConfig {
    pub rps: f64,
    pub duration: String,
}

/// Gains configuration with human-readable duration string for auto-tune.
/// Meaning, units and JSON rules are those of [`GainsConfig`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, try_from = "RawGainsSpec")]
pub enum GainsSpecConfig {
    Auto {
        autotune_duration: String,
        smoothing: f64,
    },
    Manual {
        kp: f64,
        ki: f64,
        kd: f64,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGainsSpec {
    kp: Option<f64>,
    ki: Option<f64>,
    kd: Option<f64>,
    autotune_duration: Option<String>,
    smoothing: Option<f64>,
}

impl TryFrom<RawGainsSpec> for GainsSpecConfig {
    type Error = String;

    fn try_from(raw: RawGainsSpec) -> Result<Self, String> {
        let manual = raw.kp.is_some() || raw.ki.is_some() || raw.kd.is_some();
        let auto = raw.autotune_duration.is_some() || raw.smoothing.is_some();
        match (manual, auto) {
            (true, true) => Err("gains: use either kp/ki/kd or \
                                 autotune_duration/smoothing, not both"
                .into()),
            (true, false) => Ok(GainsSpecConfig::Manual {
                kp: raw.kp.ok_or("gains: missing field `kp`")?,
                ki: raw.ki.ok_or("gains: missing field `ki`")?,
                kd: raw.kd.unwrap_or(0.0),
            }),
            (false, _) => Ok(GainsSpecConfig::Auto {
                autotune_duration: raw
                    .autotune_duration
                    .unwrap_or_else(default_autotune_duration_str),
                smoothing: raw.smoothing.unwrap_or_else(default_smoothing),
            }),
        }
    }
}

impl Default for GainsSpecConfig {
    fn default() -> Self {
        GainsSpecConfig::Auto {
            autotune_duration: default_autotune_duration_str(),
            smoothing: default_smoothing(),
        }
    }
}

fn default_autotune_duration_str() -> String {
    "3s".into()
}

fn default_smoothing() -> f64 {
    0.3
}

/// Setpoint constraint config with string-based durations for the spec layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetpointSpecConstraintConfig {
    pub id: String,
    pub metric: crate::MetricRef,
    #[serde(default)]
    pub smoother: Option<crate::SmootherConfig>,
    pub target: f64,
    #[serde(default)]
    pub gains: GainsSpecConfig,
}

/// Constraint config for the spec layer, with string-based durations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ConstraintSpecConfig {
    Threshold(crate::ThresholdConstraintConfig),
    Setpoint(SetpointSpecConstraintConfig),
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

/// Stands for a secret.
const NOT_STORED: &str = "[not stored]";

/// Stands for what only those may see who control a test.
pub const HIDDEN: &str = "[hidden]";

/// Options of a [`TestSpec`] that say nothing about the content of its requests.
/// [`without_content`](TestSpec::without_content) hides all that are not here, so a
/// new one stays hidden until somebody has thought about it.
const OPEN: &[&str] = &[
    "method",
    "duration",
    "rate",
    "num_cores",
    "timeout",
    "error_status_threshold",
    "scheduler",
    "http_version",
    "connection_policy",
    "external_metrics_field",
    "response_signal_headers",
    "max_requests",
    "autostop_threshold",
    "drain_timeout",
    "max_in_flight",
    "health_sample_rate",
    "control_trace",
    "control_interval",
    "warmup_duration",
    "refusestop_threshold",
    "target_bytes",
    "graceful_shutdown",
    "spin",
    "max_connections",
    "connect_timeout",
    "dns_mode",
    "tcp_fast_open",
    "bandwidth_limit_bps",
    "tracked_response_headers",
    "md5_check_enabled",
    "event_log",
    "criteria",
];

/// Options of which some parts are open, and which these are.
const PARTLY_OPEN: &[(&str, &[&str])] = &[
    (
        "protocol",
        &[
            "type",
            "mode",
            "framing",
            "request_size",
            "response_size",
            "expect_response",
            "latency_us",
            "error_rate",
            "matching",
            "max_sockets",
            "loss_timeout",
            "domains",
            "query_type",
            "recursion",
            "db",
            "command",
        ],
    ),
    ("plugin", &["plugin_type", "limits"]),
    (
        "tls_client",
        &[
            "verify_server",
            "ca_cert",
            "sni_override",
            "cipher_list",
            "disable_session_resumption",
        ],
    ),
];

/// Error type for TestSpec → TestConfig conversion.
#[derive(Debug)]
pub struct SpecError(pub String);

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpecError {}

impl TestSpec {
    /// Parse the durations. The result still has to be
    /// [validated](TestConfig::validate).
    pub fn into_config(self) -> Result<TestConfig, SpecError> {
        // Without `..` on either side, so that a new option cannot be forgotten.
        let Self {
            targets,
            method,
            duration,
            rate,
            headers,
            body,
            num_cores,
            timeout,
            error_status_threshold,
            scheduler,
            http_version,
            protocol,
            plugin,
            connection_policy,
            external_metrics_url,
            external_metrics_field,
            response_signal_headers,
            max_requests,
            autostop_threshold,
            drain_timeout,
            max_in_flight,
            health_sample_rate,
            control_trace,
            control_interval,
            warmup_duration,
            refusestop_threshold,
            target_bytes,
            graceful_shutdown,
            spin,
            max_connections,
            connect_timeout,
            dns_mode,
            tcp_fast_open,
            bandwidth_limit_bps,
            tls_client,
            tracked_response_headers,
            md5_check_enabled,
            event_log,
            criteria,
        } = self;
        let parse = |name: &str, text: String| {
            parse_duration(&text).map_err(|e| SpecError(format!("invalid {name}: {e}")))
        };
        let optional = |name: &str, text: Option<String>| text.map(|t| parse(name, t)).transpose();

        let external_metrics =
            MetricsSource::from_options(external_metrics_url, external_metrics_field)
                .map_err(|e| SpecError(e.to_string()))?;
        let rate = convert_rate(rate)?;
        rate.validate().map_err(|e| SpecError(e.to_string()))?;
        let default = ConnectionConfig::default();
        Ok(TestConfig {
            targets,
            method,
            duration: parse("duration", duration)?,
            rate,
            scheduler,
            headers,
            body,
            num_cores,
            connections: ConnectionConfig {
                max_connections_per_core: max_connections,
                connect_timeout: optional("connect_timeout", connect_timeout)?
                    .unwrap_or(default.connect_timeout),
                request_timeout: optional("timeout", timeout)?,
                connection_policy: connection_policy.unwrap_or(default.connection_policy),
                dns_mode,
                tcp_fast_open,
                max_in_flight_per_core: max_in_flight,
            },
            control_interval: parse("control_interval", control_interval)?,
            error_status_threshold,
            external_metrics,
            bandwidth_limit_bps,
            warmup_duration: optional("warmup_duration", warmup_duration)?,
            max_requests,
            autostop_threshold,
            refusestop_threshold,
            graceful_shutdown,
            spin,
            drain_timeout: optional("drain_timeout", drain_timeout)?,
            plugin,
            protocol,
            http_version,
            tls_client,
            target_bytes,
            tracked_response_headers,
            md5_check_enabled,
            response_signal_headers,
            event_log,
            health_sample_rate,
            control_trace,
            criteria,
        })
    }

    /// The fields that must not be written to a disk.
    fn secrets(&mut self) -> Vec<&mut String> {
        let mut secrets = Vec::new();
        if let Some(tls) = &mut self.tls_client {
            secrets.extend(tls.private_keys(NOT_STORED));
        }
        if let Some(ProtocolConfig::Redis(RedisProtocolConfig { password, .. })) =
            &mut self.protocol
        {
            secrets.extend(password);
        }
        // Targets with a password are refused, but older releases stored them.
        let urls = self
            .external_metrics_url
            .iter_mut()
            .chain(&mut self.targets);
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

    /// The test as JSON for those who may know of it, but not what it sends. Values
    /// of headers, bodies, payloads, arguments, keys and the code of a plugin are
    /// [`HIDDEN`], and so is what URLs ask for after a `?`.
    pub fn without_content(&self) -> Value {
        let mut test = serde_json::to_value(self).unwrap_or_default();
        for (name, value) in test.as_object_mut().into_iter().flatten() {
            match name.as_str() {
                name if OPEN.contains(&name) => {}
                "targets" | "external_metrics_url" => hide_query(value),
                // Each one is a pair of its name and its value.
                "headers" => match value {
                    Value::Array(headers) => {
                        for header in headers {
                            match header.as_array_mut().map(Vec::as_mut_slice) {
                                Some([_name, value]) => hide(value),
                                _ => hide(header),
                            }
                        }
                    }
                    value => hide(value),
                },
                name => {
                    let open = PARTLY_OPEN.iter().find(|(n, _)| *n == name);
                    match (open, value) {
                        (Some((_, open)), Value::Object(parts)) => {
                            for (part, value) in parts {
                                if !open.contains(&part.as_str()) {
                                    hide(value);
                                }
                            }
                        }
                        (_, value) => hide(value),
                    }
                }
            }
        }
        test
    }

    /// One-line summary of the test configuration for display in listings.
    pub fn summary(&self) -> String {
        let rate_desc = match &self.rate {
            RateSpecConfig::Static { rps } => format!("Static {rps:.0} RPS"),
            RateSpecConfig::Step { steps } => format!("Step ({} phases)", steps.len()),
            RateSpecConfig::Adaptive {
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
        format!("{rate_desc}, {}, {n_targets} target(s)", self.duration)
    }
}

/// That there is nothing can be seen.
fn hide(value: &mut Value) {
    if !value.is_null() {
        *value = HIDDEN.into();
    }
}

fn hide_query(urls: &mut Value) {
    match urls {
        Value::Array(urls) => urls.iter_mut().for_each(hide_query),
        Value::String(url) => {
            if let Some((open, _)) = url.split_once('?') {
                *url = format!("{open}?{HIDDEN}");
            }
        }
        other => hide(other),
    }
}

fn convert_rate(spec: RateSpecConfig) -> Result<RateConfig, SpecError> {
    match spec {
        RateSpecConfig::Static { rps } => Ok(RateConfig::Static { rps }),
        RateSpecConfig::Step { steps } => {
            let mut parsed = Vec::with_capacity(steps.len());
            for (dur_str, rps) in steps {
                let d = parse_duration(&dur_str)
                    .map_err(|e| SpecError(format!("invalid step duration: {e}")))?;
                parsed.push((d, rps));
            }
            Ok(RateConfig::Step { steps: parsed })
        }
        RateSpecConfig::Adaptive {
            bounds,
            warmup,
            initial_rps,
            constraints,
            increase,
            cooldown,
            floor,
            rate_change_limits,
        } => {
            let duration = |name: &str, s: &str| {
                parse_duration(s).map_err(|e| SpecError(format!("invalid {name} '{s}': {e}")))
            };
            let cooldown = cooldown
                .map(|c| -> Result<_, SpecError> {
                    let default = CooldownPolicyConfig::default();
                    Ok(CooldownPolicyConfig {
                        min_ticks: c.min_ticks.unwrap_or(default.min_ticks),
                        recovery_multiplier: c
                            .recovery_multiplier
                            .unwrap_or(default.recovery_multiplier),
                        feedback_delay: c
                            .feedback_delay
                            .map(|d| duration("cooldown feedback_delay", &d))
                            .transpose()?,
                    })
                })
                .transpose()?;
            let floor = floor
                .map(|f| -> Result<_, SpecError> {
                    let default = FloorPolicyConfig::default();
                    Ok(FloorPolicyConfig {
                        fraction: f.fraction.unwrap_or(default.fraction),
                        window: match f.window {
                            Some(w) => duration("floor window", &w)?,
                            None => default.window,
                        },
                    })
                })
                .transpose()?;
            let warmup = match warmup {
                Some(w) => {
                    let d = parse_duration(&w.duration)
                        .map_err(|e| SpecError(format!("invalid warmup duration: {e}")))?;
                    Some(WarmupConfig {
                        rps: w.rps,
                        duration: d,
                    })
                }
                None => None,
            };
            let constraints = constraints
                .into_iter()
                .map(convert_constraint_spec)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(RateConfig::Adaptive {
                bounds,
                warmup,
                initial_rps,
                constraints,
                increase,
                cooldown,
                floor,
                rate_change_limits,
            })
        }
    }
}

/// For configuration files that are written like a [`TestConfig`].
impl From<RateConfig> for RateSpecConfig {
    fn from(rate: RateConfig) -> Self {
        match rate {
            RateConfig::Static { rps } => Self::Static { rps },
            RateConfig::Step { steps } => Self::Step {
                steps: steps
                    .into_iter()
                    .map(|(at, rps)| (format_duration(at), rps))
                    .collect(),
            },
            RateConfig::Adaptive {
                bounds,
                warmup,
                initial_rps,
                constraints,
                increase,
                cooldown,
                floor,
                rate_change_limits,
            } => Self::Adaptive {
                bounds,
                warmup: warmup.map(|w| WarmupSpecConfig {
                    rps: w.rps,
                    duration: format_duration(w.duration),
                }),
                initial_rps,
                constraints: constraints
                    .into_iter()
                    .map(|constraint| match constraint {
                        ConstraintConfig::Threshold(c) => ConstraintSpecConfig::Threshold(c),
                        ConstraintConfig::Setpoint(c) => {
                            ConstraintSpecConfig::Setpoint(SetpointSpecConstraintConfig {
                                id: c.id,
                                metric: c.metric,
                                smoother: c.smoother,
                                target: c.target,
                                gains: match c.gains {
                                    GainsConfig::Auto {
                                        autotune_duration,
                                        smoothing,
                                    } => GainsSpecConfig::Auto {
                                        autotune_duration: format_duration(autotune_duration),
                                        smoothing,
                                    },
                                    GainsConfig::Manual { kp, ki, kd } => {
                                        GainsSpecConfig::Manual { kp, ki, kd }
                                    }
                                },
                            })
                        }
                    })
                    .collect(),
                increase,
                cooldown: cooldown.map(|c| CooldownSpecConfig {
                    min_ticks: Some(c.min_ticks),
                    recovery_multiplier: Some(c.recovery_multiplier),
                    feedback_delay: c.feedback_delay.map(format_duration),
                }),
                floor: floor.map(|f| FloorSpecConfig {
                    fraction: Some(f.fraction),
                    window: Some(format_duration(f.window)),
                }),
                rate_change_limits,
            },
        }
    }
}

/// Convert a `ConstraintSpecConfig` to a `ConstraintConfig`, parsing
/// string durations in `GainsSpecConfig::Auto`.
fn convert_constraint_spec(spec: ConstraintSpecConfig) -> Result<ConstraintConfig, SpecError> {
    match spec {
        ConstraintSpecConfig::Threshold(tc) => Ok(ConstraintConfig::Threshold(tc)),
        ConstraintSpecConfig::Setpoint(sc) => {
            let gains = convert_gains_spec(sc.gains)?;
            Ok(ConstraintConfig::Setpoint(SetpointConstraintConfig {
                id: sc.id,
                metric: sc.metric,
                smoother: sc.smoother,
                target: sc.target,
                gains,
            }))
        }
    }
}

/// Convert a `GainsSpecConfig` to a `GainsConfig`, parsing autotune_duration.
fn convert_gains_spec(spec: GainsSpecConfig) -> Result<GainsConfig, SpecError> {
    match spec {
        GainsSpecConfig::Auto {
            autotune_duration,
            smoothing,
        } => {
            let d = parse_duration(&autotune_duration)
                .map_err(|e| SpecError(format!("invalid autotune_duration: {e}")))?;
            Ok(GainsConfig::Auto {
                autotune_duration: d,
                smoothing,
            })
        }
        GainsSpecConfig::Manual { kp, ki, kd } => Ok(GainsConfig::Manual { kp, ki, kd }),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// As the last release has stored them, with all fields.
    #[test]
    fn stored_tests_of_older_releases_can_be_read() {
        let zero = serde_json::json!({"type": "Fixed", "params": 0});
        let protocols = serde_json::json!([
            null,
            {"type": "Tcp", "mode": "echo", "payload_hex": "00", "framing": "raw",
             "request_size": zero, "response_size": zero},
            {"type": "Udp", "payload_hex": "00", "expect_response": true},
            {"type": "Dns", "domains": "a.example,b.example", "query_type": "A",
             "recursion": true},
            {"type": "Redis", "password": null, "db": null, "command": "PING", "args": []},
        ]);
        for protocol in protocols.as_array().unwrap() {
            let spec = serde_json::json!({
                "targets": ["127.0.0.1:1"], "method": "GET", "duration": "1s",
                "rate": {"type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 2.0},
                         "warmup": null, "initial_rps": null, "constraints": [{
                             "type": "Threshold", "id": "errors", "metric": "ErrorRate",
                             "smoother": null, "class_override": null, "threshold": 5.0,
                             "persistence": 1, "self_caused_cap": null, "backoff": null}]},
                "headers": [["a", "b"]], "num_cores": 0, "timeout": "30s",
                "error_status_threshold": 400, "scheduler": {"Poisson": {"seed": null}},
                "http_version": "Http1", "protocol": protocol,
                "plugin": {"plugin_type": "Lua", "source": [1, 2]},
                "connection_policy": {"Mixed": {"persistent_ratio": 0.5,
                                                "connection_lifetime": null}},
                "external_metrics_url": null, "external_metrics_field": null,
                "max_requests": null, "autostop_threshold": null, "health_sample_rate": 0.0,
                "control_trace": null,
            });
            serde_json::from_value::<TestSpec>(spec).unwrap();
        }
    }

    /// What an option in a submitted test does is never left open.
    #[test]
    fn unknown_fields_are_errors() {
        let parse = |field: &str, value: serde_json::Value| {
            let mut spec = serde_json::json!({
                "targets": ["127.0.0.1:1"], "duration": "1s",
                "rate": {"type": "Static", "rps": 1.0},
            });
            spec[field] = value;
            serde_json::from_value::<TestSpec>(spec).map_err(|e| e.to_string())
        };
        let redis = |field: &str| {
            let mut redis = serde_json::json!({"type": "Redis", "command": "PING", "args": []});
            redis[field] = "example".into();
            redis
        };
        parse("max_requests", 1.into()).unwrap();
        parse("protocol", redis("password")).unwrap();
        parse("scheduler", serde_json::json!({"Poisson": {"seed": 1}})).unwrap();
        for (field, value) in [
            ("max_request", 1.into()),
            ("tls_client", serde_json::json!({"client_kye": "x"})),
            ("body", serde_json::json!({"base46": "x"})),
            ("protocol", redis("pasword")),
            ("scheduler", serde_json::json!({"Poisson": {"sed": 1}})),
            (
                "response_signal_headers",
                serde_json::json!([{"header": "x", "name": "y"}]),
            ),
        ] {
            let error = parse(field, value).unwrap_err();
            let expected = match field {
                "body" => "expected a string, or an object with only `base64`",
                _ => "unknown field",
            };
            assert!(error.contains(expected), "{field}: {error}");
        }
    }

    #[test]
    fn the_defaults_are_those_of_json_and_of_the_configuration() {
        let minimal = serde_json::json!({
            "targets": [], "duration": "10s", "rate": {"type": "Static", "rps": 100.0},
        });
        let minimal: TestSpec = serde_json::from_value(minimal).unwrap();
        let json = |spec: &TestSpec| serde_json::to_value(spec).unwrap();
        assert_eq!(json(&minimal), json(&TestSpec::default()));

        let from_spec = serde_json::to_value(minimal.into_config().unwrap()).unwrap();
        let mut config = serde_json::to_value(TestConfig::default()).unwrap();
        // These two have to be given.
        for field in ["duration", "targets"] {
            config[field] = from_spec[field].clone();
        }
        assert_eq!(from_spec, config);
    }

    #[test]
    fn stored_specs_have_no_secrets() {
        let spec = |extra: serde_json::Value| {
            let mut spec = serde_json::to_value(TestSpec::default()).unwrap();
            for (name, value) in extra.as_object().unwrap() {
                spec[name] = value.clone();
            }
            serde_json::from_value::<TestSpec>(spec).unwrap()
        };
        let key = "-----BEGIN PRIVATE KEY-----\nc2VjcmV0\n";
        for extra in [
            serde_json::json!({"tls_client": {"client_cert": "public", "client_key": key}}),
            serde_json::json!({"tls_client": {"client_cert": format!("public\n{key}")}}),
            serde_json::json!({"tls_client": {"ca_cert": key}}),
            serde_json::json!({"protocol": {"type": "Redis", "password": "c2VjcmV0"}}),
            serde_json::json!({"external_metrics_url": "http://me:c2VjcmV0@a/"}),
            serde_json::json!({"targets": ["redis://a:1", "redis://:c2VjcmV0@b:1"]}),
            serde_json::json!({"targets": ["http://c2VjcmV0@b/"]}),
            serde_json::json!({"external_metrics_url": "http:/me:c2VjcmV0@a/"}),
            serde_json::json!({"external_metrics_url": "http:me:c2VjcmV0@a/"}),
            serde_json::json!({"external_metrics_url": "//me:c2VjcmV0@a/"}),
            serde_json::json!({"targets": ["http://me:x/c2VjcmV0@b/"]}),
            serde_json::json!({"targets": ["redis://:x/c2VjcmV0@b:1"]}),
        ] {
            let mut with_secret = spec(extra.clone());
            assert!(!with_secret.lacks_secrets());
            assert!(with_secret.withhold_secrets());
            assert!(!with_secret.withhold_secrets(), "again");
            let stored = serde_json::to_string(&with_secret).unwrap();
            assert!(!stored.contains("c2VjcmV0"), "{stored}");
            let mut stored: TestSpec = serde_json::from_str(&stored).unwrap();
            assert!(stored.lacks_secrets(), "{extra}");
        }

        for extra in [
            serde_json::json!({"tls_client": {"ca_cert": "public"}}),
            serde_json::json!({"protocol": {"type": "Redis"}}),
            serde_json::json!({"external_metrics_url": "http://a/"}),
            serde_json::json!({"targets": ["http://a/@me", "http://a?to=me@b"]}),
        ] {
            let mut public = spec(extra);
            let before = serde_json::to_string(&public).unwrap();
            assert!(!public.withhold_secrets());
            assert_eq!(serde_json::to_string(&public).unwrap(), before);
            assert!(!public.lacks_secrets());
        }
    }

    #[test]
    fn what_a_test_sends_can_be_hidden() {
        const SECRET: &str = "secret";
        let base64 = |text: &str| {
            use base64::prelude::{Engine, BASE64_STANDARD};
            BASE64_STANDARD.encode(text)
        };
        let hex: String = SECRET.bytes().map(|b| format!("{b:02x}")).collect();
        let zero = serde_json::json!({"type": "Fixed", "params": 0});
        for (option, value, shown) in [
            (
                "targets",
                serde_json::json!(["http://a/b?key=secret", "http://b/", "a:1"]),
                serde_json::json!(["http://a/b?[hidden]", "http://b/", "a:1"]),
            ),
            (
                "external_metrics_url",
                "http://a/b?key=secret".into(),
                "http://a/b?[hidden]".into(),
            ),
            (
                "headers",
                serde_json::json!([["Authorization", "secret"], ["X", "secret"]]),
                serde_json::json!([["Authorization", HIDDEN], ["X", HIDDEN]]),
            ),
            ("body", SECRET.into(), HIDDEN.into()),
            (
                "body",
                serde_json::json!({"base64": base64(SECRET)}),
                HIDDEN.into(),
            ),
            (
                "plugin",
                serde_json::json!({"plugin_type": "Lua", "source": base64(SECRET)}),
                serde_json::json!({
                    "plugin_type": "Lua",
                    "source": HIDDEN,
                    "limits": serde_json::to_value(crate::PluginLimits::default()).unwrap(),
                }),
            ),
            (
                "protocol",
                serde_json::json!({"type": "Tcp", "mode": "echo", "payload_hex": hex,
                                   "framing": "raw", "request_size": zero,
                                   "response_size": zero}),
                serde_json::json!({"type": "Tcp", "mode": "echo", "payload_hex": HIDDEN,
                                   "framing": "raw", "request_size": zero,
                                   "response_size": zero, "expect_response": true}),
            ),
            (
                "protocol",
                serde_json::json!({"type": "Redis", "password": SECRET, "db": 1,
                                   "command": "SET", "args": ["key", SECRET]}),
                serde_json::json!({"type": "Redis", "password": HIDDEN, "db": 1,
                                   "command": "SET", "args": HIDDEN}),
            ),
            (
                "tls_client",
                serde_json::json!({"client_cert": "mine", "client_key": SECRET, "ca_cert": "ca"}),
                serde_json::json!({"client_cert": HIDDEN, "client_key": HIDDEN, "ca_cert": "ca",
                                   "verify_server": true, "sni_override": null,
                                   "cipher_list": null, "disable_session_resumption": false}),
            ),
        ] {
            let mut test = serde_json::to_value(TestSpec::default()).unwrap();
            let mut expected = test.clone();
            test[option] = value;
            expected[option] = shown;
            let test: TestSpec = serde_json::from_value(test).unwrap();
            assert_eq!(test.without_content(), expected, "{option}");
        }
    }

    /// An option that nobody has thought about is hidden, but it should not stay so.
    #[test]
    fn every_option_is_open_or_hidden_on_purpose() {
        let mut decided: Vec<_> = PARTLY_OPEN.iter().map(|(name, _)| *name).collect();
        decided.extend(OPEN);
        // These have a rule of their own, or all of it is hidden.
        decided.extend(["targets", "external_metrics_url", "headers", "body"]);
        // This names all that there are.
        let error = serde_json::from_str::<TestSpec>(r#"{"xyz": 0}"#).unwrap_err();
        let error = error.to_string();
        let options: Vec<_> = error.split('`').skip(3).step_by(2).collect();
        assert!(options.len() > decided.len() / 2, "{error}");
        let undecided: Vec<_> = options.iter().filter(|o| !decided.contains(o)).collect();
        assert!(undecided.is_empty(), "hidden for no reason: {undecided:?}");
    }

    /// A misspelled one would hide something for no reason.
    #[test]
    fn everything_that_is_open_exists() {
        let is_known = |option: &str, value: Value| {
            let mut test = serde_json::to_value(TestSpec::default()).unwrap();
            test[option] = value;
            let error = serde_json::from_value::<TestSpec>(test).err();
            !error.is_some_and(|e| e.to_string().contains("unknown field"))
        };
        for option in OPEN {
            assert!(is_known(option, Value::Null), "{option}");
        }
        let is_known_part = |option: &str, part: &str| match option {
            "protocol" => ["Tcp", "Udp", "Dns", "Redis"].iter().any(|protocol| {
                let mut value = serde_json::json!({ part: 1 });
                value["type"] = (*protocol).into();
                is_known(option, value)
            }),
            _ => is_known(option, serde_json::json!({ part: 1 })),
        };
        for (option, parts) in PARTLY_OPEN {
            for part in *parts {
                assert!(is_known_part(option, part), "{option}: {part}");
            }
            assert!(!is_known_part(option, "xyz"), "{option}");
        }
        assert!(!is_known("rates", Value::Null));
    }

    #[test]
    fn rates_of_a_configuration_can_be_written_as_those_of_a_spec() {
        let rate = serde_json::json!({"Adaptive": {
            "bounds": {"min_rps": 1.0, "max_rps": 2000.0},
            "warmup": {"rps": 5.0, "duration": {"secs": 1, "nanos": 250_000_001}},
            "initial_rps": 7.0,
            "constraints": [
                {"type": "Setpoint", "id": "p99", "metric": "LatencyP99", "target": 5.0,
                 "gains": {"autotune_duration": {"secs": 3, "nanos": 1}, "smoothing": 0.5}},
                {"type": "Setpoint", "id": "p50", "metric": "LatencyP50", "target": 5.0,
                 "gains": {"kp": 0.1, "ki": 0.2, "kd": 0.3}},
                {"type": "Threshold", "id": "errors", "metric": "ErrorRate", "threshold": 5.0},
            ],
            "increase": {"type": "Additive", "increment": 50.0},
            "cooldown": {"min_ticks": 2, "recovery_multiplier": 1.5,
                         "feedback_delay": {"secs": 6, "nanos": 0}},
            "floor": {"fraction": 0.25, "window": {"secs": 60, "nanos": 0}},
            "rate_change_limits": null,
        }});
        let step = serde_json::json!({"Step": {"steps": [[{"secs": 0, "nanos": 0}, 5.0],
                                                         [{"secs": 9, "nanos": 1}, 6.0]]}});
        for rate in [rate, step] {
            let config: RateConfig = serde_json::from_value(rate).unwrap();
            let expected = serde_json::to_value(&config).unwrap();
            let converted = convert_rate(config.into()).unwrap();
            assert_eq!(serde_json::to_value(converted).unwrap(), expected);
        }
    }

    #[test]
    fn test_spec_summary() {
        let spec = TestSpec {
            targets: vec!["http://localhost".into()],
            method: "GET".into(),
            duration: "60s".into(),
            rate: RateSpecConfig::Adaptive {
                bounds: BoundsConfig {
                    min_rps: 10.0,
                    max_rps: 50000.0,
                },
                warmup: Some(WarmupSpecConfig {
                    rps: 10.0,
                    duration: "10s".into(),
                }),
                initial_rps: None,
                constraints: vec![],
                increase: None,
                cooldown: None,
                floor: None,
                rate_change_limits: None,
            },
            ..TestSpec::default()
        };
        let summary = spec.summary();
        assert!(summary.contains("Adaptive"), "got: {summary}");
        assert!(summary.contains("50000"), "got: {summary}");
    }

    #[test]
    fn gains_spec_keeps_manual_gains_and_rejects_mixtures() {
        let parse = |json: &str| serde_json::from_str::<GainsSpecConfig>(json);
        let manual = parse(r#"{"kp": 0.3, "ki": 0.02}"#).unwrap();
        assert!(matches!(
            manual,
            GainsSpecConfig::Manual { kp, ki, kd } if (kp, ki, kd) == (0.3, 0.02, 0.0)
        ));
        let again = parse(&serde_json::to_string(&manual).unwrap()).unwrap();
        assert!(matches!(again, GainsSpecConfig::Manual { .. }));
        assert!(matches!(parse("{}").unwrap(), GainsSpecConfig::Auto { .. }));
        for bad in [
            r#"{"kp": 0.3}"#,
            r#"{"kp": 0.3, "ki": 0.02, "smoothing": 0.3}"#,
            r#"{"kP": 0.3}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn invalid_rate_is_rejected_when_the_spec_is_converted() {
        let spec: TestSpec = serde_json::from_value(serde_json::json!({
            "targets": ["http://localhost"],
            "duration": "60s",
            "rate": { "type": "Adaptive",
                      "bounds": { "min_rps": 100.0, "max_rps": 10.0 }, "constraints": [] },
        }))
        .unwrap();
        let error = spec.into_config().unwrap_err().to_string();
        assert!(error.contains("min_rps"), "{error}");
    }

    fn adaptive_spec(extra: serde_json::Value) -> Result<TestSpec, serde_json::Error> {
        let mut rate = serde_json::json!({
            "type": "Adaptive",
            "bounds": { "min_rps": 1.0, "max_rps": 10.0 },
            "constraints": [],
        });
        for (key, value) in extra.as_object().unwrap() {
            rate[key] = value.clone();
        }
        serde_json::from_value(serde_json::json!({
            "targets": ["http://localhost"], "duration": "60s", "rate": rate,
        }))
    }

    #[test]
    fn rate_policies_reach_the_controller_configuration() {
        let policies = |extra| {
            let spec = adaptive_spec(extra).unwrap();
            // Queued specs are stored as JSON.
            let json = serde_json::to_string(&spec).unwrap();
            let spec: TestSpec = serde_json::from_str(&json).unwrap();
            match spec.into_config().unwrap().rate {
                RateConfig::Adaptive {
                    increase,
                    cooldown,
                    floor,
                    rate_change_limits,
                    ..
                } => (increase, cooldown, floor, rate_change_limits),
                other => panic!("{other:?}"),
            }
        };
        let (increase, cooldown, floor, limits) = policies(serde_json::json!({
            "increase": { "type": "Additive", "increment": 5.0 },
            "cooldown": { "min_ticks": 4, "feedback_delay": "12s" },
            "floor": { "window": "2m" },
            "rate_change_limits": { "max_increase_pct": 0.1 },
        }));
        assert!(matches!(
            increase,
            Some(IncreasePolicyConfig::Additive { increment }) if increment == 5.0
        ));
        let cooldown = cooldown.unwrap();
        assert_eq!(cooldown.min_ticks, 4);
        assert_eq!(cooldown.feedback_delay, Some(Duration::from_secs(12)));
        assert_eq!(cooldown.recovery_multiplier, 1.5);
        let floor = floor.unwrap();
        assert_eq!(floor.window, Duration::from_secs(120));
        assert_eq!(floor.fraction, 0.8);
        assert_eq!(limits.unwrap().max_increase_pct, 0.1);

        let (increase, cooldown, floor, limits) = policies(serde_json::json!({}));
        assert!(increase.is_none() && cooldown.is_none() && limits.is_none());
        assert!(floor.is_none(), "omitted means default");
        let (_, _, floor, _) = policies(serde_json::json!({ "floor": null }));
        assert_eq!(floor.unwrap().fraction, 0.0, "null means disabled");
    }

    #[test]
    fn mistakes_in_a_rate_spec_are_errors() {
        for (extra, message) in [
            (serde_json::json!({ "cooldwon": {} }), "cooldwon"),
            (serde_json::json!({ "cooldown": { "ticks": 1 } }), "ticks"),
            (serde_json::json!({ "floor": { "percent": 1 } }), "percent"),
            (
                serde_json::json!({ "warmup": { "rps": 5.0, "duration": "5s", "rate": 1 } }),
                "rate",
            ),
        ] {
            let error = adaptive_spec(extra.clone()).unwrap_err().to_string();
            assert!(error.contains(message), "{extra}: {error}");
        }
        for (extra, message) in [
            (
                serde_json::json!({ "cooldown": { "feedback_delay": "soon" } }),
                "feedback_delay 'soon'",
            ),
            (
                serde_json::json!({ "floor": { "window": "soon" } }),
                "floor window 'soon'",
            ),
        ] {
            let spec = adaptive_spec(extra.clone()).unwrap();
            let error = spec.into_config().unwrap_err().to_string();
            assert!(error.contains(message), "{extra}: {error}");
        }
    }

    #[test]
    fn test_spec_into_config() {
        let spec = TestSpec {
            targets: vec!["http://localhost:8080".into()],
            method: "POST".into(),
            duration: "2m".into(),
            rate: RateSpecConfig::Static { rps: 500.0 },
            headers: vec![("X-Test".into(), "1".into())],
            num_cores: 4,
            timeout: Some("10s".into()),
            error_status_threshold: 500,
            ..TestSpec::default()
        };
        let config = spec.into_config().unwrap();
        assert_eq!(config.duration, Duration::from_secs(120));
        assert_eq!(config.request_timeout(), Duration::from_secs(10));
        assert_eq!(config.method, "POST");
        assert_eq!(config.num_cores, 4);
        assert_eq!(config.error_status_threshold, 500);
        assert!(matches!(config.rate, RateConfig::Static { rps } if (rps - 500.0).abs() < 0.01));
    }

    #[test]
    fn impossible_durations_are_errors() {
        for number in ["-1", "NaN", "inf", "-inf", "1e300"] {
            for unit in ["ms", "s", "m", "h", ""] {
                let text = format!("{number}{unit}");
                assert!(parse_duration(&text).is_err(), "{text}");
            }
        }
        assert_eq!(parse_duration("1.5m"), Ok(Duration::from_secs(90)));
        // They reach the user as an error of the test specification.
        let spec: TestSpec = serde_json::from_value(serde_json::json!({
            "targets": ["http://localhost"], "duration": "-1s",
            "rate": { "type": "Static", "rps": 1.0 },
        }))
        .unwrap();
        assert!(spec.into_config().is_err());
    }
}
