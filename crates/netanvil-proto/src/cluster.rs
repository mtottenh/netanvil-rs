//! What a leader and its agents say to each other.
//!
//! Every message is the JSON body of a `POST /cluster/<command>` to the agent.
//! `docs/architecture.md` describes how they work together.

use std::collections::BTreeMap;
use std::time::Duration;

use netanvil_metrics::LatencyHistograms;
use netanvil_types::{NodeInfo, PacketCounterDeltas, SaturationInfo, TestConfig};
use serde::{Deserialize, Serialize};

/// Version of the messages in this module. Raise it with every change that an
/// older leader or agent would misunderstand.
///
/// That includes a new field anywhere in [`TestConfig`], as agents refuse fields
/// that they do not know. With another version they say what is wrong.
pub const PROTOCOL_VERSION: u32 = 1;

/// The release that this node belongs to. Only for people to read.
pub const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// The shortest lease, so that a brief hiccup does not end a test with a short
/// control interval.
const MIN_LEASE: Duration = Duration::from_secs(5);

/// The longest time between two requests to an agent.
const MAX_HEARTBEAT: Duration = Duration::from_secs(3);

/// How often the leader asks its agents for reports: once per control interval,
/// or several times if that is long.
pub fn heartbeats_per_interval(control_interval: Duration) -> u32 {
    let intervals = control_interval
        .as_nanos()
        .div_ceil(MAX_HEARTBEAT.as_nanos());
    u32::try_from(intervals).unwrap_or(u32::MAX).max(1)
}

/// How long an agent goes on without its leader, and how long the leader waits
/// for an agent that does not answer. Two attempts in a row can fail, and the
/// third is half an interval early.
pub fn lease_for(control_interval: Duration) -> Duration {
    let heartbeat = control_interval / heartbeats_per_interval(control_interval);
    (heartbeat * 7 / 2).max(MIN_LEASE)
}

/// An ID for a leader or agent process. Different every time.
pub fn random_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    // Every `RandomState` has different keys.
    let random = std::collections::hash_map::RandomState::new();
    format!("{:016x}", random.build_hasher().finish())
}

/// Which test a message is about, and whose test that is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRef {
    pub test_id: String,
    pub leader_id: String,
}

impl std::fmt::Display for TestRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "test {} of leader {}", self.test_id, self.leader_id)
    }
}

/// Answer to `GET /info`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeDescription {
    #[serde(flatten)]
    pub node: NodeInfo,
    /// 0 for agents from before the protocol had a version.
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(default)]
    pub release: String,
    /// Different for each agent process, also if the node ID is the same.
    #[serde(default)]
    pub instance: String,
    /// The leader's test that occupies the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_with: Option<TestRef>,
}

/// The part of a [`NodeDescription`] that is the same in all versions.
#[derive(Deserialize)]
struct NodeVersion {
    #[serde(default)]
    protocol_version: u32,
    #[serde(default)]
    release: String,
}

impl NodeVersion {
    fn check(&self) -> Result<(), String> {
        if self.protocol_version == PROTOCOL_VERSION {
            return Ok(());
        }
        let release = match self.release.as_str() {
            "" => "an older release",
            release => release,
        };
        Err(format!(
            "it runs {release} with version {} of the cluster protocol, this leader runs \
             {RELEASE} with version {PROTOCOL_VERSION}; use the same release on all nodes",
            self.protocol_version
        ))
    }
}

impl NodeDescription {
    /// Read the answer to `GET /info`. Another version may have other fields, so
    /// if they cannot be read, the error is about the version first.
    pub fn read(json: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(json).map_err(|e| {
            let version = serde_json::from_slice::<NodeVersion>(json);
            let other = version.ok().and_then(|version| version.check().err());
            other.unwrap_or_else(|| format!("cannot understand the answer: {e}"))
        })
    }

    /// Whether this leader and the agent understand each other.
    pub fn check_version(&self) -> Result<(), String> {
        let (protocol_version, release) = (self.protocol_version, self.release.clone());
        let version = NodeVersion {
            protocol_version,
            release,
        };
        version.check()
    }
}

/// `prepare`: load everything that the test needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrepareRequest {
    pub protocol_version: u32,
    pub release: String,
    pub test: TestRef,
    pub lease_ms: u64,
    pub config: TestConfig,
}

/// `start` and `rate`: generate load at this rate from now on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateRequest {
    pub test: TestRef,
    /// Greater than in every earlier request for this test.
    pub seq: u64,
    pub rps: f64,
    /// See [`ReportRequest::heard_ms`].
    pub heard_ms: u64,
}

/// `report`: say how the test is going, and go on with it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportRequest {
    pub test: TestRef,
    /// [`TestReport::at_ms`] of the latest report that the leader has received,
    /// 0 before the first. The agent's lease runs from then.
    ///
    /// It does not run from the arrival of a request, because a leader that
    /// receives no answers gives the agent up, however well its requests
    /// arrive. This way the agent is always the first to end the test.
    pub heard_ms: u64,
}

/// `stop` and `result`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestRequest {
    pub test: TestRef,
}

/// Why an agent did not do what it was asked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    /// The leader speaks another version of the protocol.
    VersionMismatch,
    /// The request cannot be understood or the test cannot be run.
    Invalid,
    /// The agent is running another test.
    Busy,
    /// The agent does not know the test.
    WrongTest,
    /// The test is not in a state in which this can be done.
    WrongPhase,
    /// A newer request has already been carried out.
    OutOfOrder,
    #[serde(other)]
    Other,
}

/// Body of an answer with an error status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Refusal {
    pub ok: bool,
    pub code: RefusalCode,
    pub error: String,
}

/// How far an agent has come with a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestPhase {
    /// Loading.
    Preparing,
    /// Every I/O worker has its generator. Waiting for the start.
    Ready,
    /// Generating load.
    Running,
    /// Waiting for outstanding requests.
    Draining,
    /// Over, whether it succeeded or not.
    Finished,
}

/// Answer to `report`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestReport {
    pub test: TestRef,
    /// When this was written, on the agent's clock: milliseconds since it
    /// accepted the test.
    pub at_ms: u64,
    pub phase: TestPhase,
    /// Why the test failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// I/O workers that run the test.
    pub workers: usize,
    /// Missing until the first measurement window has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowReport>,
}

/// State of a test at the end of a measurement window. All totals are running
/// totals, so a leader that misses a report loses nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowReport {
    /// Number of the window, from 1.
    pub seq: u64,
    /// Time from the start of the test to the end of the window.
    pub elapsed_secs: f64,
    /// Everything that happened, for the rate controller.
    pub totals: Counts,
    /// Same, without the warmup. What counts for results and limits.
    pub measured: Counts,
    /// Belong to `totals`.
    pub histograms: LatencyHistograms,
    /// The part of `histograms` that does not belong to `measured`. Missing
    /// without a warmup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup: Option<LatencyHistograms>,
    /// Response header signals by name.
    #[serde(default)]
    pub signals: BTreeMap<String, SignalReport>,
    pub target_rps: f64,
    /// Smoothed over a few windows.
    pub current_rps: f64,
    /// Requests outstanding at the end of the window.
    pub in_flight: u64,
    /// About the latest window.
    pub saturation: SaturationInfo,
}

/// Counters of completed and failed requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub requests: u64,
    pub errors: u64,
    /// Part of `errors`.
    pub timeouts: u64,
    /// Requests that could not be generated. Not part of `requests`.
    pub generator_errors: u64,
    /// Requests not sent because too many were outstanding.
    pub in_flight_drops: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

impl Counts {
    fn combine(self, other: Self, f: impl Fn(u64, u64) -> Option<u64>) -> Option<Self> {
        Some(Self {
            requests: f(self.requests, other.requests)?,
            errors: f(self.errors, other.errors)?,
            timeouts: f(self.timeouts, other.timeouts)?,
            generator_errors: f(self.generator_errors, other.generator_errors)?,
            in_flight_drops: f(self.in_flight_drops, other.in_flight_drops)?,
            bytes_sent: f(self.bytes_sent, other.bytes_sent)?,
            bytes_received: f(self.bytes_received, other.bytes_received)?,
        })
    }

    /// What was added since `earlier`. `None` if a counter is lower than then.
    pub fn since(self, earlier: Self) -> Option<Self> {
        self.combine(earlier, u64::checked_sub)
    }
}

impl std::ops::AddAssign for Counts {
    fn add_assign(&mut self, other: Self) {
        let sum = self.combine(other, |a, b| Some(a.saturating_add(b)));
        *self = sum.expect("saturates");
    }
}

/// Values of a response header signal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SignalReport {
    /// Running totals of the values and how many there were.
    pub sum: f64,
    pub count: u64,
    /// In the latest window that had any.
    pub max: f64,
    pub last: f64,
}

/// Answer to `result`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestOutcome {
    /// Why the test failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Can be present for a failed test that generated load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<NodeResult>,
}

/// Exact totals of a test on one agent, without the warmup.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeResult {
    /// How long requests were being sent.
    pub duration_secs: f64,
    pub counts: Counts,
    /// Requests without an outcome when the drain timeout expired.
    pub abandoned_requests: u64,
    /// What became of datagrams, in UDP and DNS tests.
    #[serde(default)]
    pub packets: PacketCounterDeltas,
    pub histograms: LatencyHistograms,
    /// Over the whole test.
    pub saturation: SaturationInfo,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_without_a_version_is_recognized() {
        let old = r#"{"id": "a", "addr": "0.0.0.0:9090", "cores": 4, "state": "Idle"}"#;
        let node: NodeDescription = serde_json::from_str(old).unwrap();
        assert_eq!((node.protocol_version, node.node.cores), (0, 4));
    }

    #[test]
    fn unknown_refusals_are_still_refusals() {
        let body = r#"{"ok": false, "code": "from_the_future", "error": "no"}"#;
        let refusal: Refusal = serde_json::from_str(body).unwrap();
        assert_eq!(refusal.code, RefusalCode::Other);
    }

    #[test]
    fn counts_since_an_earlier_report() {
        let counts = |requests, errors| Counts {
            requests,
            errors,
            ..Default::default()
        };
        assert_eq!(counts(9, 3).since(counts(5, 3)), Some(counts(4, 0)));
        assert_eq!(counts(9, 2).since(counts(5, 3)), None);
        let mut sum = counts(1, 2);
        sum += counts(10, 20);
        assert_eq!(sum, counts(11, 22));
    }

    /// Reports are sent about once per second and agent.
    #[test]
    fn a_report_is_small_and_keeps_its_histograms() {
        let mut report = WindowReport::default();
        // Latencies of 100 us to 10 s, more spread out than in most tests.
        for i in 0..200_000u64 {
            let ns = 1e5 * 10f64.powf(5.0 * (i as f64 / 200_000.0));
            report.histograms.response_time.record(ns as u64).unwrap();
            report.histograms.service_time.record(ns as u64).unwrap();
        }
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.len() < 100_000, "{} bytes", json.len());
        let read: WindowReport = serde_json::from_str(&json).unwrap();
        assert_eq!(
            read.histograms.response_time,
            report.histograms.response_time
        );

        let empty = serde_json::to_string(&WindowReport::default()).unwrap();
        assert!(empty.len() < 2_000, "{} bytes", empty.len());
    }
}
