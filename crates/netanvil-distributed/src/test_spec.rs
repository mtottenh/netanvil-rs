//! API-facing test specification type.
//!
//! `TestSpec` is the JSON body accepted by `POST /tests`. It mirrors
//! `TestConfig` but uses human-readable duration strings (`"60s"`, `"5m"`)
//! and omits daemon-level fields (workers, mTLS, metrics port).
//!
//! The leader daemon converts `TestSpec` → `TestConfig` by parsing
//! durations and merging daemon-level defaults.

use std::time::{Duration, SystemTime};

use netanvil_types::parse::parse_duration;
use netanvil_types::{
    BoundsConfig, ConnectionConfig, ConnectionPolicy, ConstraintConfig, CooldownPolicyConfig,
    FloorPolicyConfig, GainsConfig, HttpVersion, InFlightCap, IncreasePolicyConfig, PluginConfig,
    Protocol, ProtocolConfig, RateChangeLimitsConfig, RateConfig, ResponseSignalConfig,
    SchedulerConfig, SetpointConstraintConfig, TestConfig, WarmupConfig,
};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Test ID
// ---------------------------------------------------------------------------

/// Unique identifier for a test run.
///
/// Format: `t-YYYYMMDD-HHMMSS-XXXX` where XXXX is 4 random hex chars.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TestId(pub String);

impl TestId {
    /// Generate a new test ID from the current wall-clock time. Two IDs from the
    /// same second can be equal.
    pub fn generate() -> Self {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs();

        // Convert to UTC date/time components (no chrono dependency).
        let (y, m, d, hh, mm, ss) = secs_to_utc(secs);
        let random = netanvil_proto::cluster::random_id();

        Self(format!(
            "t-{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}-{}",
            &random[..4]
        ))
    }
}

impl std::fmt::Display for TestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Convert unix timestamp to (year, month, day, hour, minute, second) in UTC.
fn secs_to_utc(secs: u64) -> (u64, u64, u64, u64, u64, u64) {
    let ss = secs % 60;
    let total_mins = secs / 60;
    let mm = total_mins % 60;
    let total_hours = total_mins / 60;
    let hh = total_hours % 24;
    let mut days = total_hours / 24;

    // Compute year from days since epoch (1970-01-01).
    let mut year = 1970u64;
    loop {
        let days_in_year = if is_leap(year) { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }

    // Compute month and day.
    let leap = is_leap(year);
    let month_days: [u64; 12] = if leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut month = 1u64;
    for &md in &month_days {
        if days < md {
            break;
        }
        days -= md;
        month += 1;
    }

    (year, month, days + 1, hh, mm, ss)
}

fn is_leap(y: u64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

// ---------------------------------------------------------------------------
// TestSpec
// ---------------------------------------------------------------------------

/// API-facing test specification. Accepted as the body of `POST /tests`.
///
/// Duration fields are strings (`"60s"`, `"5m"`, `"500ms"`) for ergonomic
/// JSON authoring. The leader parses these during `TestSpec::into_config()`.
///
/// It is stored on the disk of the leader, and the private key for a target must
/// never be. If tests with one are to be accepted, it has to be kept elsewhere.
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

    /// Stop after this many total requests.
    #[serde(default)]
    pub max_requests: Option<u64>,

    /// Stop if error count exceeds this.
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
    pub metric: netanvil_types::MetricRef,
    #[serde(default)]
    pub smoother: Option<netanvil_types::SmootherConfig>,
    pub target: f64,
    #[serde(default)]
    pub gains: GainsSpecConfig,
}

/// Constraint config for the spec layer, with string-based durations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ConstraintSpecConfig {
    Threshold(netanvil_types::ThresholdConstraintConfig),
    Setpoint(SetpointSpecConstraintConfig),
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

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
    /// Convert this spec into a `TestConfig`, parsing duration strings
    /// and filling in daemon-level defaults.
    pub fn into_config(self) -> Result<TestConfig, SpecError> {
        let duration = parse_duration(&self.duration)
            .map_err(|e| SpecError(format!("invalid duration: {e}")))?;

        let timeout = match &self.timeout {
            Some(timeout) => {
                parse_duration(timeout).map_err(|e| SpecError(format!("invalid timeout: {e}")))?
            }
            None => {
                let explicit = self.protocol.as_ref().map(|p| p.kind());
                let implied = || Some(Protocol::from_target(self.targets.first()?));
                let protocol = explicit.or_else(implied).unwrap_or(Protocol::Http);
                protocol.default_request_timeout()
            }
        };

        let drain_timeout = self
            .drain_timeout
            .map(|t| parse_duration(&t))
            .transpose()
            .map_err(|e| SpecError(format!("invalid drain_timeout: {e}")))?;

        let rate = convert_rate(self.rate)?;
        rate.validate().map_err(|e| SpecError(e.to_string()))?;

        let mut connections = ConnectionConfig {
            request_timeout: timeout,
            max_in_flight_per_core: self.max_in_flight,
            ..Default::default()
        };
        if let Some(policy) = self.connection_policy {
            connections.connection_policy = policy;
        }

        Ok(TestConfig {
            targets: self.targets,
            method: self.method,
            duration,
            rate,
            scheduler: self.scheduler,
            headers: self.headers,
            num_cores: self.num_cores,
            connections,
            control_interval: Duration::from_secs(3),
            error_status_threshold: self.error_status_threshold,
            external_metrics_url: self.external_metrics_url,
            external_metrics_field: self.external_metrics_field,
            bandwidth_limit_bps: None,
            warmup_duration: None,
            max_requests: self.max_requests,
            autostop_threshold: self.autostop_threshold,
            refusestop_threshold: None,
            graceful_shutdown: true,
            drain_timeout,
            plugin: self.plugin,
            protocol: self.protocol,
            http_version: self.http_version,
            tls_client: None,
            target_bytes: None,
            tracked_response_headers: Vec::new(),
            md5_check_enabled: false,
            response_signal_headers: self.response_signal_headers,
            event_log: None,
            health_sample_rate: self.health_sample_rate,
            control_trace: self.control_trace,
        })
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
                .map(|c| convert_constraint_spec(c))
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

// ---------------------------------------------------------------------------
// Test entry (shared state for the test queue)
// ---------------------------------------------------------------------------

/// Status of a test in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TestStatus {
    Queued,
    Starting,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl TestStatus {
    /// Whether the test is over.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

impl std::fmt::Display for TestStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queued => write!(f, "queued"),
            Self::Starting => write!(f, "starting"),
            Self::Running => write!(f, "running"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

/// Metadata for a test visible in listings.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TestInfo {
    pub id: TestId,
    pub status: TestStatus,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub config_summary: String,
    /// Why the test failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// ISO 8601 timestamp from SystemTime (no chrono dependency).
pub fn format_timestamp(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (y, mo, d, h, mi, s) = secs_to_utc(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As the last release has stored them, with all fields.
    #[test]
    fn default_timeout_depends_on_the_protocol() {
        let timeout = |target: &str, more: serde_json::Value| {
            let mut spec = serde_json::json!({
                "targets": [target],
                "duration": "10s",
                "rate": { "type": "Static", "rps": 100.0 },
            });
            let more = more.as_object().unwrap().clone();
            spec.as_object_mut().unwrap().extend(more);
            let spec: TestSpec = serde_json::from_value(spec).unwrap();
            spec.into_config()
                .unwrap()
                .connections
                .request_timeout
                .as_secs()
        };
        let none = || serde_json::json!({});
        assert_eq!(timeout("http://localhost", none()), 30);
        assert_eq!(timeout("tcp://localhost:1", none()), 30);
        assert_eq!(timeout("udp://localhost:1", none()), 5);
        assert_eq!(timeout("dns://localhost:1", none()), 5);
        let explicit = serde_json::json!({ "timeout": "30s" });
        assert_eq!(timeout("udp://localhost:1", explicit), 30);
        // The section says it if the target does not.
        let udp = ProtocolConfig::Udp(Default::default());
        let udp = serde_json::json!({ "protocol": udp });
        assert_eq!(timeout("localhost:1", udp), 5);
    }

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
            // It would be stored with the test.
            (
                "tls_client",
                serde_json::json!({"client_key": "-----BEGIN PRIVATE KEY-----"}),
            ),
            ("protocol", redis("pasword")),
            ("scheduler", serde_json::json!({"Poisson": {"sed": 1}})),
            (
                "response_signal_headers",
                serde_json::json!([{"header": "x", "name": "y"}]),
            ),
        ] {
            let error = parse(field, value).unwrap_err();
            assert!(error.contains("unknown field"), "{field}: {error}");
        }
    }

    #[test]
    fn test_id_format() {
        let id = TestId::generate();
        assert!(id.0.starts_with("t-"), "got: {}", id.0);
        assert_eq!(id.0.len(), 22, "got: {}", id.0); // t-YYYYMMDD-HHMMSS-XXXX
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
            headers: vec![],
            num_cores: 0,
            timeout: None,
            error_status_threshold: 400,
            scheduler: SchedulerConfig::default(),
            http_version: HttpVersion::default(),
            protocol: None,
            plugin: None,
            connection_policy: None,
            external_metrics_url: None,
            external_metrics_field: None,
            response_signal_headers: vec![],
            max_requests: None,
            autostop_threshold: None,
            drain_timeout: None,
            max_in_flight: InFlightCap::Auto,
            health_sample_rate: 0.0,
            control_trace: None,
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
            scheduler: SchedulerConfig::default(),
            http_version: HttpVersion::Http1,
            protocol: None,
            plugin: None,
            connection_policy: None,
            external_metrics_url: None,
            external_metrics_field: None,
            response_signal_headers: vec![],
            max_requests: None,
            autostop_threshold: None,
            drain_timeout: None,
            max_in_flight: InFlightCap::Auto,
            health_sample_rate: 0.01,
            control_trace: None,
        };
        let config = spec.into_config().unwrap();
        assert_eq!(config.duration, Duration::from_secs(120));
        assert_eq!(config.connections.request_timeout, Duration::from_secs(10));
        assert_eq!(config.method, "POST");
        assert_eq!(config.num_cores, 4);
        assert_eq!(config.error_status_threshold, 500);
        assert!(matches!(config.rate, RateConfig::Static { rps } if (rps - 500.0).abs() < 0.01));
    }

    #[test]
    fn test_format_timestamp() {
        // 2026-01-01T00:00:00Z = 1767225600
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1767225600);
        assert_eq!(format_timestamp(t), "2026-01-01T00:00:00Z");
    }

    #[test]
    fn test_secs_to_utc_epoch() {
        assert_eq!(secs_to_utc(0), (1970, 1, 1, 0, 0, 0));
    }

    #[test]
    fn test_secs_to_utc_known_date() {
        // 2024-02-29T12:30:45Z (leap year) = 1709209845
        let (y, m, d, h, mi, s) = secs_to_utc(1709209845);
        assert_eq!((y, m, d, h, mi, s), (2024, 2, 29, 12, 30, 45));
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
