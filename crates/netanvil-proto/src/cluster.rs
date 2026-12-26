//! What a leader and its agents say to each other.
//!
//! Every message is the JSON body of a `POST /cluster/<command>` to the agent.
//! `docs/architecture.md` describes how they work together.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use netanvil_metrics::LatencyHistograms;
use netanvil_types::counts::merge_header_counts;
use netanvil_types::{
    FirstErrors, HeaderCounts, NodeInfo, PacketCounterDeltas, Placement, PlannedLoad,
    SaturationInfo, SignalValues, TestConfig,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;

use netanvil_types::text::printable;
pub use netanvil_types::Counts;

use crate::log::Line;
use crate::watch::Thread;

/// Version of the messages in this module. Raise it with every change that an
/// older leader or agent would misunderstand.
///
/// That includes a new field anywhere in [`TestConfig`], as agents refuse fields
/// that they do not know. With another version they say what is wrong.
pub const PROTOCOL_VERSION: u32 = 14;

/// The release that this node belongs to. Only for people to read.
pub const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// The shortest lease, so that a brief hiccup does not end a test with a short
/// control interval.
const MIN_LEASE: Duration = Duration::from_secs(5);

/// The longest time between two requests to an agent.
pub const MAX_HEARTBEAT: Duration = Duration::from_secs(3);

/// The longest error of an agent that is kept, here and at the leader. It can repeat any part
/// of the test, and an agent that somebody has taken over can say anything. The last test of
/// an agent keeps its error, and a leader keeps the errors of all agents for each test.
pub const MAX_AGENT_ERROR_BYTES: usize = 4096;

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TestRef {
    pub test_id: String,
    pub leader_id: String,
}

/// The longest names, numbers and IDs that an agent tells its leaders. They come into the
/// log and to everybody who asks a leader, so nobody must be able to fill these.
pub const MAX_WORD_BYTES: usize = 128;

/// The same for the name of a CA, which has many parts.
pub const MAX_CA_NAME_BYTES: usize = 1024;

fn check_length(name: &str, text: &str, max: usize) -> Result<(), String> {
    match text.len() > max {
        false => Ok(()),
        true => Err(format!(
            "{name} has {} bytes, but no more than {max} are possible",
            text.len()
        )),
    }
}

impl TestRef {
    /// Whether these are short words. An agent tells all of its leaders which tests it was
    /// used for last, and must not become useless for them by one of these.
    pub fn check(&self) -> Result<(), String> {
        let is_id = |id: &String| {
            (1..=MAX_WORD_BYTES).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
        };
        match [&self.test_id, &self.leader_id].into_iter().all(is_id) {
            true => Ok(()),
            false => Err(format!(
                "the ID of a test and that of a leader have 1 to {MAX_WORD_BYTES} ASCII \
                 characters and no spaces"
            )),
        }
    }
}

impl std::fmt::Display for TestRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (test, leader) = (printable(&self.test_id), printable(&self.leader_id));
        write!(f, "test {test} of leader {leader}")
    }
}

/// Answer to `GET /info`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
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
    /// The last test of each leader since the start of the agent, the latest one first. No
    /// more than [`MAX_LEADERS`].
    #[serde(default)]
    pub last_uses: Vec<LastUse>,
    /// What it knows about certificates that have been revoked.
    #[serde(default)]
    pub revocation_lists: RevocationLists,
}

/// How many leaders an agent remembers. Nobody can make up a name, as it is in the
/// certificate.
pub const MAX_LEADERS: usize = 16;

/// A leader has brought a test to an agent.
///
/// Somebody with a copy of a leader's key looks like this leader. So agents tell each
/// leader what happened before, for people to compare that with what they know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LastUse {
    /// Another one for each use.
    pub id: String,
    /// The name in the certificate of the leader.
    pub leader: String,
    /// The number of that certificate.
    pub serial: String,
    /// From where, as the agent sees it.
    #[schema(value_type = String)]
    pub address: IpAddr,
    /// `None` for one that was started by hand, which no leader controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<TestRef>,
    /// How long ago that was, by the clock of the agent.
    pub ago_ms: u64,
    /// From where the leader has just asked that gets to know this.
    #[schema(value_type = String)]
    pub your_address: IpAddr,
}

impl LastUse {
    /// Whether everybody can be shown this.
    fn check(&self) -> Result<(), String> {
        check_length("the ID of a use", &self.id, MAX_WORD_BYTES)?;
        check_length("the name of a leader", &self.leader, MAX_WORD_BYTES)?;
        check_length("a serial number", &self.serial, MAX_WORD_BYTES)?;
        self.test.as_ref().map_or(Ok(()), TestRef::check)
    }
}

/// One for each CA that somebody trusts.
pub type RevocationLists = Vec<RevocationList>;

/// The newest list of revoked certificates of a CA. Two of them are the same if all of
/// this is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RevocationList {
    /// The name of the CA.
    pub ca: String,
    /// Each list of a CA has a higher one than the list before. `None` without a list:
    /// then the certificates that the CA has revoked are still accepted.
    pub number: Option<String>,
    /// When the CA has signed the list.
    pub issued: Option<String>,
}

impl RevocationList {
    /// Whether everybody can be shown this.
    fn check(&self) -> Result<(), String> {
        check_length("the name of a CA", &self.ca, MAX_CA_NAME_BYTES)?;
        for known in [&self.number, &self.issued].into_iter().flatten() {
            check_length("the number or time of a list", known, MAX_WORD_BYTES)?;
        }
        Ok(())
    }
}

/// `revoked`: refuse the certificates in these lists.
///
/// The agent only believes the CAs that it trusts anyway, so it does not matter which
/// leader brings a list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokedRequest {
    /// The test of this leader that the agent is running, if there is one. A test ends when
    /// no certificate counts any more with which somebody has controlled it. So the agent
    /// has to know that this leader has another one than at the beginning, before it sees
    /// that one in the lists.
    pub test: Option<TestRef>,
    /// In PEM form, one after the other.
    pub lists: String,
}

/// Answer to `revoked`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokedAnswer {
    /// What the agent goes by now.
    pub revocation_lists: RevocationLists,
}

impl RevokedAnswer {
    /// Whether everybody can be shown this.
    pub fn check(&self) -> Result<(), String> {
        self.revocation_lists
            .iter()
            .try_for_each(RevocationList::check)
    }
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
            "" => "an older release".into(),
            release if release.len() > MAX_WORD_BYTES => "another release".into(),
            release => printable(release),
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

    /// Whether everybody can be shown this.
    pub fn check(&self) -> Result<(), String> {
        let hint = "use --node-id to change it";
        let id = self.node.id.check();
        id.map_err(|problem| format!("{problem}; {hint}"))?;
        check_length("a release", &self.release, MAX_WORD_BYTES)?;
        check_length("the ID of a process", &self.instance, MAX_WORD_BYTES)?;
        self.busy_with.as_ref().map_or(Ok(()), TestRef::check)?;
        if self.last_uses.len() > MAX_LEADERS {
            let uses = self.last_uses.len();
            return Err(format!("no agent remembers {uses} leaders"));
        }
        self.last_uses.iter().try_for_each(LastUse::check)?;
        self.revocation_lists
            .iter()
            .try_for_each(RevocationList::check)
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
    /// What this agent is probably going to have to do, for it to compare with
    /// its machine. The configuration has no rate.
    pub planned_load: PlannedLoad,
}

/// Answer to `prepare`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrepareAnswer {
    /// The [ID](LastUse::id) of this use. Nobody but the agent can choose it, so its leader
    /// can tell it from one of somebody else with the same name.
    pub use_id: String,
    /// The last use in the name of this leader before this one, if there was one since the
    /// start of the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_use: Option<LastUse>,
}

impl PrepareAnswer {
    /// Whether everybody can be shown this.
    pub fn check(&self) -> Result<(), String> {
        check_length("the ID of a use", &self.use_id, MAX_WORD_BYTES)?;
        self.last_use.as_ref().map_or(Ok(()), LastUse::check)
    }
}

/// `start`: begin to generate load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartRequest {
    pub rate: RateRequest,
    /// Which of the workers of all agents are those of this one.
    pub placement: Placement,
}

/// `rate`: generate load at this rate from now on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateRequest {
    pub test: TestRef,
    /// Greater than in every earlier request for this test.
    pub seq: u64,
    pub rps: f64,
    /// How many requests the agent may send during the whole test, not counting
    /// those of the warmup, nor those that were due but that it could not send.
    /// Never less than before. `None` = any number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_requests: Option<u64>,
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
    /// There if somebody looks at the test. An agent of an earlier release does not
    /// know this, and answers without.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "if_understood"
    )]
    pub details: Option<DetailsRequest>,
}

/// What somebody wants to know who looks at a test. It decides nothing, so without an
/// answer, or with one that the leader does not understand, everything goes on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailsRequest {
    /// The number of the latest line of the agent's log that the leader has. Missing if
    /// it has none: then the first one is that with which this test began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_after: Option<u64>,
    /// Somebody looks at one of the agent's threads, and wants to know what else uses
    /// its CPUs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closely: bool,
}

/// Another release can have more to say about something that is only shown. That must
/// not be a reason to refuse the rest, and to count an agent as lost.
fn if_understood<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// `stop`: send no more requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopRequest {
    pub test: TestRef,
    /// Nor wait for the answers to earlier ones. Otherwise, it can be repeated
    /// without any effect: whoever gets no answer does so.
    #[serde(default)]
    pub now: bool,
    /// The load has come to its end, by its duration or a limit of the test, and
    /// nobody cuts it off. A worker that is behind then still sends what was due
    /// before, as at the end of a test on one node.
    #[serde(default)]
    pub load_ended: bool,
}

/// `result`.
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

/// More I/O workers than any machine has.
const MAX_WORKERS: usize = 1 << 16;

fn check_time(name: &str, secs: f64) -> Result<(), String> {
    match Duration::try_from_secs_f64(secs) {
        Ok(_) => Ok(()),
        Err(_) => Err(format!("{name} is not a time: {secs}")),
    }
}

/// For rates and ratios.
fn check_rates(name: &str, values: &[f64]) -> Result<(), String> {
    match values.iter().find(|v| !v.is_finite() || **v < 0.0) {
        None => Ok(()),
        Some(value) => Err(format!("{name} cannot be {value}")),
    }
}

fn check_saturation(s: &SaturationInfo) -> Result<(), String> {
    let values = [
        s.backpressure_ratio,
        s.delayed_request_ratio,
        s.connection_wait_ratio,
        s.rate_achievement,
        s.spin_ratio,
    ];
    check_rates("saturation", &values)?;
    let sampled = [
        s.cpu_affinity_ratio,
        s.tcp_rtt_mean_ms,
        s.tcp_rtt_max_ms,
        s.tcp_retransmit_ratio,
    ];
    let sampled: Vec<_> = sampled.into_iter().flatten().collect();
    check_rates("saturation", &sampled)
}

fn check_first_errors(errors: &FirstErrors<f64>) -> Result<(), String> {
    let mut times = errors.iter().map(|(_, at, _)| at);
    times.try_for_each(|at| check_time("the time of an error", at))
}

impl TestReport {
    /// Whether the leader can calculate with this.
    pub fn check(&self) -> Result<(), String> {
        if self.workers > MAX_WORKERS {
            return Err(format!("no agent has {} workers", self.workers));
        }
        let Some(window) = &self.window else {
            return Ok(());
        };
        check_time("elapsed_secs", window.elapsed_secs)?;
        check_rates("target_rps", &[window.target_rps])?;
        check_first_errors(&window.first_errors)?;
        for signal in window.signals.values() {
            check_time("last_at", signal.last_at)?;
        }
        check_saturation(&window.saturation)
    }
}

impl NodeResult {
    /// Whether the leader can calculate with this, and it is not less than what
    /// the agent has `reported` before.
    pub fn check(&self, reported: Option<&WindowReport>) -> Result<(), String> {
        check_time("duration_secs", self.duration_secs)?;
        check_time("last_sent_secs", self.last_sent_secs)?;
        check_first_errors(&self.tally.first_errors)?;
        check_saturation(&self.saturation)?;
        match reported {
            Some(report) if self.tally.counts.since(report.measured).is_none() => Err(format!(
                "it is less than what was reported during the test, for example {} instead of \
                 {} requests",
                self.tally.counts.requests, report.measured.requests
            )),
            _ => Ok(()),
        }
    }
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
    /// Whether the configuration is wrong, as with a plugin that does not
    /// compile, or needs more than the agent's machine allows. Nothing was sent
    /// then. Like [`RefusalCode::Invalid`], but it takes longer to find out.
    #[serde(default)]
    pub invalid: bool,
    /// Limits of the agent's machine that matter for the test: all that are known
    /// by now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// I/O workers that run the test.
    pub workers: usize,
    /// Missing until the first measurement window has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowReport>,
    /// If the leader has asked for them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "if_understood"
    )]
    pub details: Option<Details>,
}

/// Answer to a [`DetailsRequest`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Details {
    /// What the threads of the test have done since the leader asked the last time.
    /// Empty if that is not known, or not yet.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "if_understood"
    )]
    pub threads: Vec<Thread>,
    /// What came next in the agent's log. If that is a lot, the rest follows later.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "if_understood"
    )]
    pub lines: Vec<Line>,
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
    /// Belong to `measured`.
    #[serde(default, skip_serializing_if = "HeaderCounts::is_empty")]
    pub header_counts: HeaderCounts,
    /// Belong to `measured`.
    #[serde(default)]
    pub packets: PacketCounterDeltas,
    /// Requests that were not sent because a worker was behind. Belong to `measured`,
    /// unlike those in `saturation`.
    #[serde(default)]
    pub backpressure_drops: u64,
    /// Belong to `measured`. The times are seconds since the start of the test.
    #[serde(default)]
    pub first_errors: FirstErrors<f64>,
    pub target_rps: f64,
    /// Requests outstanding at the end of the window.
    pub in_flight: u64,
    /// About the latest window.
    pub saturation: SaturationInfo,
    /// How this compares with what was asked for. Only for people to look at. Missing
    /// from an earlier release.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "if_understood"
    )]
    pub load: Option<Load>,
}

/// The load compared with what was asked for. Running totals as well, if nothing else is
/// said.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Load {
    /// The time that all of this is about, since the start of the test. Workers report a
    /// little before a window ends.
    pub secs: f64,
    /// Requests that were due in it.
    pub due: f64,
    /// Those that were not sent because a worker or the timer thread was too far behind.
    pub dropped: u64,
    /// Same, without the warmup.
    pub dropped_measured: u64,
    /// Those that started more than a millisecond late.
    pub delayed: u64,
    /// How long all requests together waited before they started: until they were handed
    /// to a worker, until that looked at them, and for others in the same worker.
    pub timer_delay_ns: u64,
    pub worker_delay_ns: u64,
    pub task_delay_ns: u64,
    /// The longest that a request waited, in each of the latest windows: that which this
    /// report is about, the one before it, and so on.
    pub longest_delays_ns: Vec<u64>,
}

/// Values of a response header signal. `sum` and `count` are running totals.
/// `max` and `last` are those of the latest window that had any, and `last_at`
/// is in seconds since the start of the test. The agents start together, so
/// their times can be compared.
pub type SignalReport = SignalValues<f64>;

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
    /// How long requests were being sent. If the agent had used up all that it
    /// was allowed to send, until the next one would have been due.
    pub duration_secs: f64,
    /// When the last request was sent, in the same time.
    pub last_sent_secs: f64,
    /// How many I/O workers sent them.
    #[serde(default)]
    pub workers: usize,
    pub tally: Tally,
    /// Over the whole test.
    pub saturation: SaturationInfo,
    /// This is only what the leader knows from the reports of an agent that did
    /// not deliver its result. `saturation` is then that of the last window.
    #[serde(skip)]
    pub is_partial: bool,
}

/// The part of a result that can be added up.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Tally {
    pub counts: Counts,
    /// Requests that were not sent because a worker was behind.
    pub backpressure_drops: u64,
    /// Requests without an outcome when the drain timeout expired. This and all
    /// others that are `None` are not known.
    pub abandoned_requests: Option<u64>,
    /// What became of datagrams, in UDP and DNS tests.
    #[serde(default)]
    pub packets: PacketCounterDeltas,
    pub histograms: LatencyHistograms,
    /// How many latencies are longer than the histogram can record.
    pub latency_overflow_count: Option<u64>,
    #[serde(default, skip_serializing_if = "HeaderCounts::is_empty")]
    pub header_counts: HeaderCounts,
    /// Threads that did not stop in time.
    pub stuck_threads: Option<u64>,
    /// The times are seconds since the start of the test.
    #[serde(default)]
    pub first_errors: FirstErrors<f64>,
}

impl Tally {
    /// What is not known of one part is left out of the sum.
    pub fn add(&mut self, other: &Self) {
        let add = |sum: &mut Option<u64>, more: Option<u64>| {
            if let Some(more) = more {
                *sum.get_or_insert(0) += more;
            }
        };
        self.counts += other.counts;
        self.backpressure_drops += other.backpressure_drops;
        add(&mut self.abandoned_requests, other.abandoned_requests);
        self.packets += other.packets;
        self.histograms.merge(&other.histograms);
        add(
            &mut self.latency_overflow_count,
            other.latency_overflow_count,
        );
        merge_header_counts(&mut self.header_counts, &other.header_counts);
        add(&mut self.stuck_threads, other.stuck_threads);
        self.first_errors.merge(&other.first_errors);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::FailureKind;
    use serde_json::{json, Value};

    #[test]
    fn a_sum_has_everything_of_its_parts() {
        let part = |n: u64, message: &str| {
            let mut tally = Tally {
                backpressure_drops: n,
                abandoned_requests: Some(n),
                latency_overflow_count: Some(n),
                stuck_threads: Some(n),
                ..Default::default()
            };
            tally.counts.requests = n;
            tally.packets.sent = n;
            tally.histograms.response_time.record(n).unwrap();
            tally
                .first_errors
                .add(FailureKind::Broken, n as f64, message);
            tally
        };
        let mut sum = part(1, "earlier");
        sum.add(&part(2, "later"));
        // What is not known of a part is left out.
        sum.add(&Tally::default());
        let counted = [
            Some(sum.counts.requests),
            Some(sum.packets.sent),
            Some(sum.backpressure_drops),
            sum.abandoned_requests,
            sum.latency_overflow_count,
            sum.stuck_threads,
        ];
        assert_eq!(counted, [Some(3); 6]);
        assert_eq!(sum.histograms.response_time.len(), 2);
        assert_eq!(sum.first_errors.list()[0].message, "earlier");
    }

    /// The leader calculates with it.
    #[test]
    fn the_time_of_an_error_has_to_be_one() {
        for (at, is_usable) in [(1.0, true), (-1.0, false), (f64::NAN, false)] {
            let mut errors = FirstErrors::default();
            errors.add(FailureKind::Broken, at, "reset");
            let window = WindowReport {
                first_errors: errors.clone(),
                ..Default::default()
            };
            let report = TestReport {
                test: TestRef {
                    test_id: "t".into(),
                    leader_id: "l".into(),
                },
                at_ms: 0,
                phase: TestPhase::Running,
                error: None,
                invalid: false,
                warnings: Vec::new(),
                workers: 1,
                window: Some(window),
                details: None,
            };
            assert_eq!(report.check().is_ok(), is_usable, "{at}");
            let mut result = NodeResult::default();
            result.tally.first_errors = errors;
            assert_eq!(result.check(None).is_ok(), is_usable, "{at}");
        }
    }

    #[test]
    fn an_agent_without_a_version_is_recognized() {
        let old = r#"{"id": "a", "addr": "0.0.0.0:9090", "cores": 4, "state": "Idle"}"#;
        let node: NodeDescription = serde_json::from_str(old).unwrap();
        assert_eq!((node.protocol_version, node.node.cores), (0, 4));
    }

    /// Whoever controls one agent could otherwise fill the log of each leader, and what it
    /// answers to everybody.
    #[test]
    fn an_agent_only_says_what_is_short() {
        use netanvil_types::{NodeId, NodeState};
        let short = || "x".repeat(MAX_WORD_BYTES);
        let long = || "x".repeat(MAX_WORD_BYTES + 1);
        let test = || TestRef {
            test_id: short(),
            leader_id: short(),
        };
        let used = || LastUse {
            id: short(),
            leader: short(),
            serial: short(),
            address: "10.0.0.1".parse().unwrap(),
            test: Some(test()),
            ago_ms: u64::MAX,
            your_address: "10.0.0.1".parse().unwrap(),
        };
        let list = || RevocationList {
            ca: "x".repeat(MAX_CA_NAME_BYTES),
            number: Some(short()),
            issued: Some(short()),
        };
        let description = || NodeDescription {
            node: NodeInfo {
                id: NodeId(short()),
                addr: String::new(),
                cores: 1,
                state: NodeState::Idle,
            },
            protocol_version: PROTOCOL_VERSION,
            release: short(),
            instance: short(),
            busy_with: Some(test()),
            last_uses: vec![used(); MAX_LEADERS],
            revocation_lists: vec![list(); 3],
        };
        assert_eq!(description().check(), Ok(()));
        let answer = |last_use| PrepareAnswer {
            use_id: short(),
            last_use,
        };
        assert_eq!(answer(Some(used())).check(), Ok(()));
        assert_eq!(answer(None).check(), Ok(()));

        let refuses = |change: fn(&mut NodeDescription, String)| {
            let mut changed = description();
            change(&mut changed, long());
            let error = changed.check().unwrap_err();
            assert!(error.len() < 3 * MAX_WORD_BYTES, "{error}");
        };
        refuses(|said, long| said.node.id.0 = long);
        refuses(|said, _| said.node.id.0 = "a\nb".into());
        refuses(|said, long| said.release = long);
        refuses(|said, long| said.instance = long);
        refuses(|said, long| said.busy_with.as_mut().unwrap().test_id = long);
        refuses(|said, _| said.last_uses.push(said.last_uses[0].clone()));

        let about_uses: [fn(&mut LastUse, String); 4] = [
            |used, long| used.id = long,
            |used, long| used.leader = long,
            |used, long| used.serial = long,
            |used, long| used.test.as_mut().unwrap().leader_id = long,
        ];
        for change in about_uses {
            let (mut said, mut used) = (description(), used());
            change(&mut used, long());
            assert!(answer(Some(used.clone())).check().is_err());
            said.last_uses[MAX_LEADERS - 1] = used;
            assert!(said.check().is_err());
        }
        let mut other = answer(None);
        other.use_id = long();
        assert!(other.check().is_err());

        let about_lists: [fn(&mut RevocationList, String); 3] = [
            |list, _| list.ca.push('x'),
            |list, long| list.number = Some(long),
            |list, long| list.issued = Some(long),
        ];
        for change in about_lists {
            let (mut said, mut list) = (description(), list());
            change(&mut list, long());
            let revocation_lists = vec![list.clone()];
            assert!(RevokedAnswer { revocation_lists }.check().is_err());
            said.revocation_lists[2] = list;
            assert!(said.check().is_err());
        }
        let revocation_lists = vec![list()];
        assert_eq!(RevokedAnswer { revocation_lists }.check(), Ok(()));
    }

    /// It comes into the log as well.
    #[test]
    fn a_long_release_is_not_repeated() {
        let mut version = NodeVersion {
            protocol_version: PROTOCOL_VERSION + 1,
            release: "9.9.9".into(),
        };
        assert!(version.check().unwrap_err().contains("it runs 9.9.9 with"));
        version.release = "9".repeat(MAX_WORD_BYTES + 1);
        let error = version.check().unwrap_err();
        assert!(error.contains("it runs another release with"), "{error}");
    }

    #[test]
    fn unknown_refusals_are_still_refusals() {
        let body = r#"{"ok": false, "code": "from_the_future", "error": "no"}"#;
        let refusal: Refusal = serde_json::from_str(body).unwrap();
        assert_eq!(refusal.code, RefusalCode::Other);
    }

    /// Releases with the same messages can still know more or less about what is only
    /// shown.
    #[test]
    fn details_never_make_a_message_unusable() {
        let report = json!({
            "test": { "test_id": "t", "leader_id": "l" },
            "at_ms": 5,
            "phase": "running",
            "workers": 2,
            "window": serde_json::to_value(WindowReport { seq: 7, ..Default::default() }).unwrap(),
        });
        let read = |report: &Value| serde_json::from_value::<TestReport>(report.clone()).unwrap();
        let old = read(&report);
        assert_eq!((old.details, old.window.unwrap().load), (None, None));

        let mut new = report;
        new["window"]["load"] = serde_json::to_value(Load {
            due: 10.5,
            ..Default::default()
        })
        .unwrap();
        new["details"] = json!({
            "threads": [{ "role": "timer", "figures": {}, "cause": "no_time_left" }],
            "lines": [{ "number": 4, "age_ms": 0, "level": "warn", "text": "x" }],
        });
        let known = read(&new);
        assert_eq!(known.window.unwrap().load.unwrap().due, 10.5);
        let details = known.details.unwrap();
        assert_eq!((details.threads.len(), details.lines.len()), (1, 1));

        new["details"]["threads"][0]["cause"] = "bewitched".into();
        new["window"]["load"] = "a lot".into();
        let partly = read(&new);
        assert_eq!(partly.window.unwrap().load, None);
        let details = partly.details.unwrap();
        assert_eq!((details.threads.len(), details.lines.len()), (0, 1));
        new["details"] = 3.into();
        assert_eq!(read(&new).details, None);

        let question = |details: Value| {
            let request = json!({ "test": new["test"], "heard_ms": 9, "details": details });
            serde_json::from_value::<ReportRequest>(request).unwrap()
        };
        assert_eq!(question(json!([])).heard_ms, 9);
        let closely = DetailsRequest {
            closely: true,
            ..Default::default()
        };
        assert_eq!(question(json!({ "closely": true })).details, Some(closely));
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
