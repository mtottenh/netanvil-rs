//! What a running test looks like to somebody who watches it.
//!
//! A dashboard shows tests of this machine, tests on many agents, and tests of a
//! leader somewhere else. These types describe all of them, and travel between
//! agents, leader and viewer. **This file is the only place that makes them from
//! what the engine measures**, so a change of the names there ends here.
//!
//! `None` always means "unknown", never zero. Times without a unit in their name
//! are in milliseconds if they are latencies, and otherwise in seconds.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use netanvil_metrics::WorkerWindow;
use netanvil_types::config::{ConstraintConfig, InternalMetric, MetricRef, SignalDirection};
use netanvil_types::target::without_secrets;
use netanvil_types::text::printable;
use netanvil_types::{
    BeforePause, ClientSignal, ConnectionUse, ControllerType, ControllerView, Counts, FailureKind,
    HttpVersion, MetricsSummary, Protocol, ProtocolConfig, RateConfig, SaturationInfo,
    SchedulerConfig, ServerSignal, TcpTestMode, TestConfig, UdpMatching, Waited,
};
use serde::{Deserialize, Serialize};

/// Seconds since the test began to send.
pub type Secs = f64;

// --- What is shown ---------------------------------------------------------------

/// A test at one moment.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Greater than in every earlier one. There can be gaps.
    pub number: u64,
    /// Since it began to send. 0 while it prepares.
    pub at: Secs,
    /// The time that the figures are about.
    pub interval: Secs,
    /// How long before `at` that time was over. Agents only report whole seconds, and an
    /// answer can be missing.
    #[serde(default, skip_serializing_if = "is_no_time")]
    pub lag: Secs,
    pub phase: Phase,
    /// The rate at which somebody holds the test, whatever its controller wants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<f64>,
    pub figures: Figures,
    #[serde(default, skip_serializing_if = "Signals::is_empty")]
    pub signals: Signals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Control>,
    pub nodes: Vec<Node>,
}

fn is_no_time(secs: &Secs) -> bool {
    *secs == 0.0
}

fn is_not(so: &bool) -> bool {
    !so
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Nothing is sent yet.
    #[default]
    Preparing,
    Warmup,
    Running,
    /// Nothing is sent any more, but some requests are not answered yet.
    Draining,
    Finished,
}

/// What does not change with every snapshot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct About {
    /// How to call the test: its ID at a leader, or its target.
    pub name: String,
    /// Protocol and targets.
    pub what: String,
    /// How long it is going to send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned: Option<Secs>,
    /// The first part of that, which does not count for the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup: Option<Secs>,
    /// How often there are new figures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<Secs>,
    /// Whether it runs on agents. Otherwise there is one node, which is this
    /// machine.
    pub on_agents: bool,
    /// What its requests can wait for in the client.
    #[serde(default)]
    pub needs: Needs,
    /// They can be for different targets.
    #[serde(default, skip_serializing_if = "is_not")]
    pub several_targets: bool,
    /// It does not wait for answers, so nobody knows what the target does with the requests.
    #[serde(default, skip_serializing_if = "is_not")]
    pub no_answers: bool,
    /// Requests are due at random times, so in some intervals there are more than in others.
    #[serde(default, skip_serializing_if = "is_not")]
    pub is_random: bool,
    /// More about the nodes, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nodes: BTreeMap<String, AboutNode>,
}

/// What a request has to itself while it is under way. If there are too few of them, the
/// next one has to wait, and what helps depends on what it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Needs {
    /// Nobody has said, or the server chooses.
    #[default]
    Unknown,
    /// All requests share what there is.
    Nothing,
    /// `--max-connections` says how many there are to each target.
    Connection,
    /// `--udp-max-sockets` says how many there are.
    UdpSocket,
    /// The machine says how many there are.
    DnsSocket,
    /// The server says how many of them the connection of each worker can have.
    Stream,
}

impl Needs {
    pub fn of(config: &TestConfig) -> Self {
        match &config.protocol {
            ProtocolConfig::Http(http) => match http.http_version {
                HttpVersion::Http1 => Self::Connection,
                HttpVersion::Http2 | HttpVersion::Http2c => Self::Stream,
                HttpVersion::Auto => Self::Unknown,
            },
            ProtocolConfig::Tcp(_) | ProtocolConfig::Redis(_) => Self::Connection,
            // Without a reply, or with a number in it, one socket is enough for all.
            ProtocolConfig::Udp(udp) => match (udp.expect_response, udp.matching) {
                (true, UdpMatching::Raw) => Self::UdpSocket,
                (true, UdpMatching::Sequenced) | (false, _) => Self::Nothing,
            },
            ProtocolConfig::Dns(_) => Self::DnsSocket,
        }
    }
}

/// Whether a request is done when it is written, because nothing comes back.
fn gets_no_answers(config: &TestConfig) -> bool {
    match &config.protocol {
        ProtocolConfig::Udp(udp) => !udp.expect_response,
        ProtocolConfig::Tcp(tcp) => {
            let is_exchange = matches!(tcp.mode, TcpTestMode::RR | TcpTestMode::CRR);
            !tcp.awaits_replies() || is_exchange && tcp.response_size.is_zero()
        }
        ProtocolConfig::Http(_) | ProtocolConfig::Dns(_) | ProtocolConfig::Redis(_) => false,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AboutNode {
    pub address: String,
    /// What it said about its machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// An agent, or the only machine of a test.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub name: String,
    pub state: State,
    /// How long ago it has told something new.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<Secs>,
    /// Why it does not take part in the test any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub figures: Figures,
    #[serde(default, skip_serializing_if = "Signals::is_empty")]
    pub signals: Signals,
    /// Its threads. If nobody looks at this node, only those in trouble.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<Thread>,
    /// How busy each of its workers is, in percent. If that is known, those that are not
    /// among the threads are in no trouble.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub busy: Vec<Option<u8>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Preparing,
    Running,
    /// Nobody knows what it did since the last snapshot. It counts as lost if that goes on.
    Silent,
    /// It waits for its last requests.
    Draining,
    Finished,
    /// It does not answer any more.
    Lost,
    /// It could not run the test, or not to its end.
    Failed,
}

/// The same figures for a test, a node and a thread.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Figures {
    /// Requests per second that were due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<f64>,
    /// Those that were sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<f64>,
    /// Those with an outcome, whatever it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<f64>,
    /// How long successful requests took, from the time at which they were due.
    #[serde(default, skip_serializing_if = "Quantiles::is_unknown")]
    pub response: Quantiles,
    /// The time that the target took of that. The difference is the time that they waited in
    /// the client, see [`Delays`].
    #[serde(default, skip_serializing_if = "Quantiles::is_unknown")]
    pub service: Quantiles,
    /// Requests per second that waited for an answer in vain. They have no latency, but
    /// are slower than all that have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<f64>,
    /// Part of the requests that started more than a millisecond late.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delays: Option<Delays>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<u64>,
    /// How many of these wait for a connection or a socket. They are not sent yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<u64>,
    /// How many connections there are, if hardly any was free at the last snapshot and at this
    /// one, while requests waited. Then, they took all requests that were `sent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_connections: Option<u64>,
    /// Requests wait although the test allows more connections: the limit on open files does
    /// not. For several, this is so wherever requests wait.
    #[serde(default, skip_serializing_if = "is_not")]
    pub too_few_files: bool,
    /// `None` if there is no limit, too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Failures>,
}

/// Latencies in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Quantiles {
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p99: Option<f64>,
}

/// Where requests waited in the client, in milliseconds on average.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Delays {
    /// For the timer thread, which hands them out.
    pub timer: f64,
    /// For a worker that was asleep or busy.
    pub worker: f64,
    /// For other requests in the worker, and to be generated.
    pub tasks: f64,
    /// For a connection, once they had started. `None` if that is not known, as with the
    /// streams of HTTP/2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<f64>,
    /// The longest time before one of them started.
    pub longest: f64,
}

netanvil_types::kinds! {
    /// What became of a request without success.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Kind {
        /// The target answered with an error.
        Rejected,
        TimedOut,
        NoConnection,
        /// The exchange with the target failed half way.
        Broken,
        /// It failed in the client.
        FailedHere,
        /// Not sent, because the worker was too far behind to take it.
        Dropped,
        /// Not sent, because too many others were not answered yet.
        NotSent,
        /// The generator made no request.
        NotGenerated,
    }
}

impl Kind {
    /// Where the errors of the result are shown.
    fn of(failure: FailureKind) -> Self {
        match failure {
            FailureKind::Rejected => Self::Rejected,
            FailureKind::NotConnected => Self::NoConnection,
            FailureKind::TimedOut => Self::TimedOut,
            FailureKind::Broken => Self::Broken,
            FailureKind::ClientError => Self::FailedHere,
            FailureKind::GeneratorError => Self::NotGenerated,
        }
    }

    /// Whether the target has a part in it.
    pub fn is_of_target(self) -> bool {
        match self {
            Self::Rejected | Self::TimedOut | Self::NoConnection | Self::Broken => true,
            Self::FailedHere | Self::Dropped | Self::NotSent | Self::NotGenerated => false,
        }
    }
}

/// Requests without success. What is missing did not happen.
///
/// Most of the time, there are none, or a few kinds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "BTreeMap<Kind, Failed>", into = "BTreeMap<Kind, Failed>")]
pub struct Failures(Vec<(Kind, Failed)>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Failed {
    pub per_sec: f64,
    /// Since the end of the warm-up, as in the result. Not known for a thread.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Why the engine counts the target or the client as saturated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signals {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target: Vec<ServerSignal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub client: Vec<ClientSignal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Hands the requests to the workers.
    Timer,
    Worker(u16),
}

/// A thread of a test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub role: Role,
    /// The CPUs that it may use, such as `5` or `0-3,8`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<Time>,
    /// Who else used its CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub others: Option<Others>,
    /// How long it has not reported, if that is too long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent: Option<Secs>,
    pub figures: Figures,
    /// Why it is in trouble. `None` if it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}

/// How a thread spent the last interval, as parts of it. The rest was free.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Time {
    pub works: f64,
    /// Ready to run, but without a CPU.
    pub waits: f64,
}

/// Who else used the CPUs of a thread, as parts of their time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Others {
    /// Threads of this and other programs.
    pub programs: f64,
    pub interrupts: f64,
    /// Given to other machines by the hypervisor.
    pub stolen: f64,
    /// The programs that used most of it, if that was looked at. Others may not be
    /// visible from where the test runs, as in a container. No more than
    /// [`Self::MOST_USERS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<User>,
    /// What shares a core with its CPU, and slows it down when it is busy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sibling: Option<Sibling>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct User {
    /// Such as `postgres (pid 812)`, or `worker 2 of this test`.
    pub name: String,
    pub part: f64,
}

/// The other CPUs of a physical core.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sibling {
    pub cpus: String,
    pub busy: f64,
}

/// Why a thread is in trouble.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// It is ready to run, but others have its CPU.
    CpuTaken(By),
    /// All its time is used up.
    NoTimeLeft,
    /// Requests wait for others in the same worker.
    SlowTasks,
    /// It does not report any more.
    Silent,
    Unclear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Programs,
    Interrupts,
    Hypervisor,
    /// The process has used up the CPU time that it may use, as in a container
    /// with a limit.
    Quota,
    Unknown,
}

/// What the controller of the rate does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Control {
    pub kind: ControllerType,
    /// The rate that it wants, also while another one is held.
    pub wants: f64,
    /// While somebody pauses the test: the rate before that. The snapshots may not show it,
    /// because it lasted only for a moment, or the pause is long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_pause: Option<BeforePause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub least: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub most: Option<f64>,
    /// It is looking for a rate to begin with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_exploring: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<Limit>,
    /// How many more there are. None of them holds the rate back.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub other_limits: u64,
    /// What holds the rate back: the name of a limit, or another reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_back_by: Option<String>,
    /// It does not raise the rate for so long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_increase_for: Option<Secs>,
    /// The planned steps, if there are any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
}

/// A schedule with steps. There can be many thousands of them, and this is a part of
/// each snapshot, so it only has those near the current one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// How many steps there are.
    pub count: usize,
    /// The current one. The first one is 0.
    pub current: usize,
    /// The highest rate of all steps.
    pub most: f64,
    /// Which step the first one of `near` is.
    pub first: usize,
    /// When each step begins or has begun, and its rate. Without a time if somebody has
    /// jumped to a later one: then it was at another time, or never.
    pub near: Vec<(Option<Secs>, f64)>,
}

/// A rule of an adaptive controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    pub name: String,
    pub metric: String,
    /// `ms`, `%`, or empty if it is not known.
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<f64>,
    /// `None` as long as it follows from measurements that are still missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<f64>,
    /// The value is to be reached instead of avoided.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_goal: bool,
    /// Low values are the bad ones, such as of the free capacity of a server.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_lowest: bool,
}

impl Limit {
    /// How much of what is allowed is used: above 1 is too much. `None` if it is not
    /// known, and for a goal.
    pub fn used(&self) -> Option<f64> {
        let allowed = self.allowed.filter(|allowed| *allowed > 0.0)?;
        let now = self.now.filter(|_| !self.is_goal)?;
        Some(match self.is_lowest {
            // Nothing left is far too little, but still a number.
            true => allowed / now.max(allowed * 1e-3),
            false => now / allowed,
        })
    }
}

// --- From the engine ----------------------------------------------------------------

/// Numbers for people do not need more than six digits, and every other one would
/// have to be sent.
pub fn rounded(value: f64) -> f64 {
    if value == 0.0 || !value.is_finite() {
        return value;
    }
    // Powers of ten above 1 are exact, those below are not.
    let digits = 5 - value.abs().log10().floor() as i32;
    let scale = 10_f64.powi(digits.abs().min(300));
    match digits >= 0 {
        true => (value * scale).round() / scale,
        false => (value / scale).round() * scale,
    }
}

fn known(value: f64) -> Option<f64> {
    value.is_finite().then(|| rounded(value.max(0.0)))
}

fn ms(ns: u64) -> f64 {
    rounded(ns as f64 / 1e6)
}

fn mean_ms(sum_ns: u64, count: u64) -> f64 {
    rounded(sum_ns as f64 / count.max(1) as f64 / 1e6)
}

/// The requests in flight at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InFlight {
    pub requests: u64,
    /// How the connections were used. `None` if that is not known.
    pub connections: Option<ConnectionUse>,
}

impl InFlight {
    pub fn of(saturation: &SaturationInfo) -> Self {
        Self {
            requests: saturation.in_flight_count,
            connections: saturation.connections,
        }
    }

    /// `None` if the worker has not reported.
    pub fn of_worker(window: &WorkerWindow) -> Option<Self> {
        Some(Self {
            requests: window.in_flight?,
            connections: window.connections,
        })
    }

    fn waiting(self) -> Option<u64> {
        let all = self.connections?;
        // Otherwise it is at least so many.
        let is_known = all.waiting > 0 || !all.has_streams;
        is_known.then_some(all.waiting.min(self.requests))
    }

    /// The requests that are on their way to the target. One that waits for a connection is not
    /// sent yet.
    fn sent(self) -> u64 {
        self.requests - self.waiting().unwrap_or(0)
    }

    /// All connections, if requests wait and hardly any is free. If there are more targets than
    /// one, those of one of them can be free while requests wait for another. A few can be
    /// between two requests.
    fn all_busy(self) -> Option<u64> {
        let all = self.connections?;
        // Several requests can share one that has streams.
        let all = (all.waiting > 0 && !all.has_streams).then_some(all.open)?;
        (self.sent() as f64 >= 0.95 * all as f64).then_some(all)
    }

    fn lacks_files(self) -> bool {
        self.connections.is_some_and(|all| all.at_file_limit)
    }
}

/// How many targets there are, `None` if a plugin decides. Those that are the same but for what
/// follows the host share their connections.
fn number_of_targets(config: &TestConfig) -> Option<usize> {
    let is_http = config.protocol.kind() == Protocol::Http;
    let targets = config.targets.iter().map(|t| origin_of(t, is_http));
    let targets = targets.collect::<BTreeSet<_>>().len();
    config.plugin.is_none().then_some(targets)
}

/// Targets for which this is the same share their connections.
fn origin_of(target: &str, is_http: bool) -> &str {
    let start = target.find("://").map_or(0, |at| at + 3);
    let rest = &target[start..];
    let end = start + rest.find(['/', '?', '#']).unwrap_or(rest.len());
    // Without encryption, it is another connection.
    &target[if is_http { 0 } else { start }..end]
}

/// What the engine measured in a while, for a test or a node.
pub struct Measured<'a> {
    pub length: Duration,
    /// Requests that were due in this time.
    pub due: Option<f64>,
    /// What a request has to itself. Those that were sent are given up as well if others need a
    /// socket.
    pub needs: Needs,
    /// What had an outcome in this time, and since the end of the warm-up.
    pub counts: Counts,
    pub totals: Counts,
    /// Requests that were dropped since the end of the warm-up, because a worker
    /// was too far behind.
    pub dropped_total: u64,
    /// At the beginning.
    pub in_flight_before: Option<InFlight>,
    /// At the end.
    pub in_flight: Option<InFlight>,
    pub window: &'a MetricsSummary,
    pub saturation: &'a SaturationInfo,
}

/// Whether requests that were sent are given up if others need the room.
fn gives_up_sent(needs: Needs) -> bool {
    match needs {
        Needs::Nothing | Needs::UdpSocket | Needs::DnsSocket => true,
        Needs::Connection | Needs::Stream | Needs::Unknown => false,
    }
}

/// How many requests were sent: those with an outcome that were, and those that are on their way
/// now but were not before. If some time out or are given up while others wait, it can be less,
/// because nobody knows whether they had a connection.
fn sent(
    counts: &Counts,
    needs: Needs,
    before: Option<InFlight>,
    now: Option<InFlight>,
) -> Option<u64> {
    let never_sent = match gives_up_sent(needs) {
        true => counts.not_issued,
        // With connections, the client hardly ever gives a request up that it has sent.
        false => counts.client_errors,
    };
    let started = counts.requests.saturating_sub(never_sent);
    let sent = started.saturating_add(now?.sent());
    Some(sent.saturating_sub(before?.sent()))
}

/// The connections, if they were all in use from the beginning to the end, and nearly all
/// requests that had one were answered. Then how many there are says how long the target needs.
/// Nobody knows whether those that timed out had one.
fn busy_connections(
    counts: &Counts,
    needs: Needs,
    before: Option<InFlight>,
    now: Option<InFlight>,
) -> Option<u64> {
    let given_up = match gives_up_sent(needs) {
        true => counts.client_errors,
        false => 0,
    };
    let are_answered = (counts.timeouts + given_up) * 100 <= counts.requests;
    before?.all_busy().filter(|_| are_answered)?;
    now?.all_busy()
}

fn failures(secs: f64, counts: &Counts, dropped: u64, totals: Option<(&Counts, u64)>) -> Failures {
    let of = |counts: &Counts, dropped: u64, kind| {
        let failed = FailureKind::ALL.iter().filter(|f| Kind::of(**f) == kind);
        let failed: u64 = failed.map(|failure| failure.count(counts)).sum();
        // These are no failures of a request in the result.
        let not_sent = match kind {
            Kind::Dropped => dropped,
            Kind::NotSent => counts.in_flight_drops,
            Kind::Rejected
            | Kind::TimedOut
            | Kind::NoConnection
            | Kind::Broken
            | Kind::FailedHere
            | Kind::NotGenerated => 0,
        };
        failed + not_sent
    };
    let all = Kind::ALL.iter().copied().map(|kind| {
        let failed = Failed {
            per_sec: rounded(of(counts, dropped, kind) as f64 / secs),
            total: totals.map_or(0, |(totals, dropped)| of(totals, dropped, kind)),
        };
        (kind, failed)
    });
    all.filter(|(_, failed)| *failed != Failed::default())
        .collect()
}

/// Response and service times.
pub fn latencies(window: &MetricsSummary) -> [Quantiles; 2] {
    [
        Quantiles {
            p50: window.latency_p50_ns.map(ms),
            p90: window.latency_p90_ns.map(ms),
            p99: window.latency_p99_ns.map(ms),
        },
        Quantiles {
            p50: window.service_time_p50_ns.map(ms),
            p90: window.service_time_p90_ns.map(ms),
            p99: window.service_time_p99_ns.map(ms),
        },
    ]
}

impl Figures {
    pub fn new(measured: &Measured) -> Self {
        let (window, saturation) = (measured.window, measured.saturation);
        let secs = measured.length.as_secs_f64().max(1e-3);
        let per_sec = |count: f64| known(count / secs);
        let (counts, needs) = (&measured.counts, measured.needs);
        let (before, now) = (measured.in_flight_before, measured.in_flight);
        let sent = sent(counts, needs, before, now);
        let sent = sent.and_then(|sent| per_sec(sent as f64));
        let [response, service] = latencies(window);
        // Without requests, the engine says zero.
        let had_requests = window.total_requests > 0;
        Self {
            asked: measured.due.and_then(per_sec),
            sent,
            done: per_sec(measured.counts.requests as f64),
            response,
            service,
            late: had_requests
                .then_some(saturation.delayed_request_ratio)
                .and_then(known),
            delays: had_requests.then(|| Delays {
                timer: ms(saturation.timer_delay_mean_ns),
                worker: ms(saturation.worker_delay_mean_ns),
                tasks: ms(saturation.task_delay_mean_ns),
                connection: counts.connection_wait_mean_ns().map(ms),
                longest: ms(saturation.scheduling_delay_max_ns),
            }),
            unanswered: per_sec(Waited::new(&measured.counts, 0).unanswered as f64),
            in_flight: now.map(|now| now.requests),
            waiting: now.and_then(InFlight::waiting),
            busy_connections: busy_connections(counts, needs, before, now),
            too_few_files: now.is_some_and(InFlight::lacks_files),
            in_flight_limit: limit(saturation.in_flight_capacity),
            failed: Some(failures(
                secs,
                &measured.counts,
                saturation.backpressure_drops,
                Some((&measured.totals, measured.dropped_total)),
            )),
        }
    }

    /// The figures of one worker. It is `asked` for as many requests as the others.
    pub fn of_worker(
        window: &WorkerWindow,
        length: Duration,
        asked: Option<f64>,
        needs: Needs,
        before: Option<InFlight>,
    ) -> Self {
        let secs = length.as_secs_f64().max(1e-3);
        let per_sec = |count: f64| known(count / secs);
        let counts = &window.counts;
        let requests = counts.requests;
        let now = InFlight::of_worker(window);
        let sent = sent(counts, needs, before, now);
        let sent = sent.and_then(|sent| per_sec(sent as f64));
        Self {
            asked: asked.and_then(known),
            sent,
            done: per_sec(requests as f64),
            response: Quantiles {
                p99: window.response_p99_ns.map(ms),
                ..Default::default()
            },
            service: Quantiles {
                p99: window.service_p99_ns.map(ms),
                ..Default::default()
            },
            late: (requests > 0).then(|| rounded(window.delayed as f64 / requests as f64)),
            delays: (requests > 0).then(|| Delays {
                timer: mean_ms(window.timer_delay_sum_ns, requests),
                worker: mean_ms(window.worker_delay_sum_ns, requests),
                tasks: mean_ms(window.task_delay_sum_ns, requests),
                connection: Some(mean_ms(counts.connection_wait_ns, requests)),
                longest: ms(window.longest_delay_ns),
            }),
            unanswered: per_sec(Waited::new(counts, 0).unanswered as f64),
            in_flight: now.map(|now| now.requests),
            waiting: now.and_then(InFlight::waiting),
            busy_connections: busy_connections(counts, needs, before, now),
            too_few_files: now.is_some_and(InFlight::lacks_files),
            in_flight_limit: limit(window.in_flight_capacity),
            failed: Some(failures(secs, counts, window.dropped, None)),
        }
    }

    /// The figures of a whole from those of its parts, such as of a test from those of
    /// its agents. Latencies cannot be added up, so they are given.
    ///
    /// A part of which only the totals are known does not send any more. If it was
    /// `asked` for something, nobody knows what became of that: the whole has done what the
    /// others have done, of what all were asked for.
    pub fn sum(parts: &[&Self], response: Quantiles, service: Quantiles) -> Self {
        let known: Vec<_> = parts.iter().filter(|part| part.done.is_some()).collect();
        let failed = Kind::ALL.iter().copied().map(|kind| {
            let parts = parts.iter().filter_map(|part| part.failed(kind));
            let failed = parts.fold(Failed::default(), |sum, part| Failed {
                per_sec: sum.per_sec + part.per_sec,
                total: sum.total.saturating_add(part.total),
            });
            let per_sec = rounded(failed.per_sec);
            (kind, Failed { per_sec, ..failed })
        });
        let failed = failed.filter(|(_, failed)| *failed != Failed::default());
        let failed = parts
            .iter()
            .any(|part| part.failed.is_some())
            .then(|| failed.collect());
        if known.is_empty() {
            return Self {
                failed,
                ..Default::default()
            };
        }
        let sum = |of: fn(&Self) -> Option<f64>| {
            let sum = known.iter().map(|part| of(part)).sum::<Option<f64>>();
            sum.map(rounded)
        };
        let of_others = parts.iter().filter(|part| part.done.is_none());
        let asked_of_others: f64 = of_others.filter_map(|part| part.asked).sum();
        let count = |of: fn(&Self) -> Option<u64>| {
            let mut parts = known.iter().map(|part| of(part));
            parts.try_fold(0_u64, |sum, part| Some(sum.saturating_add(part?)))
        };
        // Each request counts the same, wherever it was sent.
        let mean = |of: &dyn Fn(&Self) -> Option<f64>| {
            let parts = known
                .iter()
                .filter_map(|part| Some((of(part)?, part.done?)));
            let (sum, all) = parts.fold((0.0, 0.0), |(sum, all), (value, requests)| {
                (sum + value * requests, all + requests)
            });
            (all > 0.0).then(|| rounded(sum / all))
        };
        let delay = |of: fn(&Delays) -> f64| mean(&|part| part.delays.as_ref().map(of));
        // More may wait where it is not known, so this is still the least.
        let waiting = known.iter().filter_map(|part| part.waiting);
        let waiting = waiting.fold(0, u64::saturating_add);
        let is_certain = known.iter().all(|part| part.waiting.is_some());
        let longest = known.iter().filter_map(|part| Some(part.delays?.longest));
        let mut that_wait = known.iter().filter(|part| part.waiting > Some(0));
        // Otherwise, the test can allow some of them more.
        let have_all_too_few_files = waiting > 0 && that_wait.all(|part| part.too_few_files);
        Self {
            asked: sum(|part| part.asked).map(|asked| rounded(asked + asked_of_others)),
            sent: sum(|part| part.sent),
            done: sum(|part| part.done),
            response,
            service,
            late: mean(&|part| part.late),
            delays: longest.reduce(f64::max).map(|longest| Delays {
                timer: delay(|delays| delays.timer).unwrap_or_default(),
                worker: delay(|delays| delays.worker).unwrap_or_default(),
                tasks: delay(|delays| delays.tasks).unwrap_or_default(),
                connection: known
                    .iter()
                    .all(|part| part.delays.is_none_or(|delays| delays.connection.is_some()))
                    .then(|| mean(&|part| part.delays?.connection))
                    .flatten(),
                longest,
            }),
            unanswered: sum(|part| part.unanswered),
            in_flight: count(|part| part.in_flight),
            waiting: Some(waiting).filter(|waiting| is_certain || *waiting > 0),
            busy_connections: count(|part| part.busy_connections),
            too_few_files: have_all_too_few_files,
            in_flight_limit: count(|part| part.in_flight_limit),
            failed,
        }
    }

    /// What is left to say about something that sends nothing any more, from its result:
    /// `dropped` are requests for which a worker was too far behind.
    pub fn of_result(counts: &Counts, dropped: u64) -> Self {
        let failed = failures(1.0, counts, dropped, Some((counts, dropped)));
        let figures = Self {
            failed: Some(failed),
            ..Default::default()
        };
        figures.only_totals()
    }

    /// The same without a result.
    pub fn only_totals(&self) -> Self {
        let total = |(kind, failed): &(Kind, Failed)| {
            let per_sec = 0.0;
            (*kind, Failed { per_sec, ..*failed })
        };
        let failed = self.failed.as_ref();
        Self {
            failed: failed.map(|failed| failed.0.iter().map(total).collect()),
            ..Default::default()
        }
    }

    /// How many requests ended in this way.
    pub fn failed(&self, kind: Kind) -> Option<Failed> {
        Some(self.failed.as_ref()?.of(kind))
    }

    /// Part of the requests with an outcome that failed, and not in the client.
    pub fn failed_by_target(&self) -> Option<f64> {
        let done = self.done.filter(|done| *done > 0.0)?;
        let failed = self.failed.as_ref()?;
        let of_target = Kind::ALL.iter().copied().filter(|kind| kind.is_of_target());
        Some(of_target.map(|kind| failed.of(kind).per_sec).sum::<f64>() / done)
    }

    /// Part of the requests that were due that was sent.
    pub fn achieved(&self) -> Option<f64> {
        let asked = self.asked.filter(|asked| *asked > 0.0)?;
        Some(self.sent? / asked)
    }

    /// The part of the requests that waited for an answer in vain, without those that show
    /// nothing about how long it takes, such as the rejected ones.
    pub fn unanswered_part(&self) -> Option<f64> {
        let (failed, unanswered) = (self.failed.as_ref()?, self.unanswered?);
        let is_done = |kind: &Kind| kind.is_of_target() || *kind == Kind::FailedHere;
        let failures = Kind::ALL.iter().copied().filter(is_done);
        let failures: f64 = failures.map(|kind| failed.of(kind).per_sec).sum();
        let all = (self.done? - failures).max(0.0) + unanswered;
        (all > 0.0).then(|| unanswered / all)
    }

    /// Part of the requests that were due that was done. It is low if this side does
    /// not send them, and also if the target does not answer.
    pub fn fulfilled(&self) -> Option<f64> {
        let asked = self.asked.filter(|asked| *asked > 0.0)?;
        Some(self.done? / asked)
    }
}

impl Failures {
    pub fn of(&self, kind: Kind) -> Failed {
        let failed = self.0.iter().find(|(k, _)| *k == kind);
        failed.map_or(Failed::default(), |(_, failed)| *failed)
    }
}

impl FromIterator<(Kind, Failed)> for Failures {
    fn from_iter<I: IntoIterator<Item = (Kind, Failed)>>(failed: I) -> Self {
        Self(failed.into_iter().collect())
    }
}

impl From<BTreeMap<Kind, Failed>> for Failures {
    fn from(failed: BTreeMap<Kind, Failed>) -> Self {
        failed.into_iter().collect()
    }
}

impl From<Failures> for BTreeMap<Kind, Failed> {
    fn from(failed: Failures) -> Self {
        failed.0.into_iter().collect()
    }
}

/// The engine says 0 if there is none.
fn limit(capacity: u64) -> Option<u64> {
    (capacity > 0).then_some(capacity)
}

impl Quantiles {
    pub fn is_unknown(&self) -> bool {
        *self == Self::default()
    }
}

impl Signals {
    pub fn is_empty(&self) -> bool {
        self.target.is_empty() && self.client.is_empty()
    }
}

impl From<&SaturationInfo> for Signals {
    fn from(info: &SaturationInfo) -> Self {
        Self {
            target: info.server_signals.clone(),
            client: info.client_signals.clone(),
        }
    }
}

impl Role {
    /// The thread that the engine gives this name.
    pub fn of_thread(name: &str) -> Option<Self> {
        match name.strip_prefix("netanvil-")? {
            "timer" => Some(Self::Timer),
            name => name.strip_prefix("io-")?.parse().ok().map(Self::Worker),
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timer => f.write_str("timer"),
            Self::Worker(number) => write!(f, "worker {number}"),
        }
    }
}

impl Node {
    pub fn thread(&self, role: Role) -> Option<&Thread> {
        self.threads.iter().find(|thread| thread.role == role)
    }

    /// Whether anything is known about its threads, also about those that are not here.
    pub fn knows_threads(&self) -> bool {
        self.busy.iter().any(Option::is_some)
    }
}

/// So many threads in trouble are kept of a moment that is over. If there are more, whole
/// agents are in trouble, and that can be seen without them.
const MOST_IN_TROUBLE: usize = 64;

impl Snapshot {
    pub fn node(&self, name: &str) -> Option<&Node> {
        self.nodes.iter().find(|node| node.name == name)
    }

    /// Threads take most of the room. When a moment is over, only those in trouble are
    /// worth it, and only if they are few.
    pub fn forget_threads(&mut self) {
        let is_in_trouble = |thread: &Thread| thread.cause.is_some();
        let threads = self.nodes.iter().flat_map(|node| &node.threads);
        let are_few = threads.filter(|t| is_in_trouble(t)).count() <= MOST_IN_TROUBLE;
        for node in &mut self.nodes {
            node.threads.retain(is_in_trouble);
            if !are_few && !node.threads.is_empty() {
                node.threads.clear();
                // Nobody knows any more which ones that were.
                node.busy.fill(None);
            }
            node.threads.shrink_to_fit();
        }
    }

    /// Names, messages and numbers come from other machines. Make them fit for a
    /// screen, whatever they are.
    pub fn make_harmless(&mut self) {
        bound(&mut self.at, LONGEST);
        bound(&mut self.interval, LONGEST);
        bound(&mut self.lag, LONGEST);
        bound_if_known(&mut self.held, MOST);
        self.figures.make_harmless();
        self.nodes.iter_mut().for_each(Node::make_harmless);
        if let Some(control) = &mut self.control {
            control.make_harmless();
        }
    }
}

/// No number of requests, milliseconds or bytes is greater than this.
const MOST: f64 = 1e15;
/// Seconds: more than 100 years.
const LONGEST: f64 = 4e9;
/// Bytes of a name. Longer ones do not help anybody.
const MAX_NAME: usize = 200;
/// What is in every snapshot has to be small: a test can have any number of rules and of
/// steps. Nobody writes more rules than that, and no screen has more lines.
const MAX_LIMITS: usize = 100;
const MAX_STEPS: usize = 100;

fn bound(value: &mut f64, most: f64) {
    // JSON has no others, so nothing real is lost.
    *value = if value.is_finite() {
        value.clamp(0.0, most)
    } else {
        0.0
    };
}

/// What cannot be a value is not known.
fn bound_if_known(value: &mut Option<f64>, most: f64) {
    *value = value.and_then(known).map(|value| value.clamp(0.0, most));
}

fn clean(text: &mut String) {
    if let std::borrow::Cow::Owned(changed) = printable(text) {
        *text = changed;
    }
    if text.len() > MAX_NAME {
        let ends = text.char_indices().map(|(at, _)| at);
        let end = ends.take_while(|end| *end <= MAX_NAME).last();
        text.truncate(end.unwrap_or(0));
        text.push('…');
    }
}

impl Node {
    pub fn make_harmless(&mut self) {
        clean(&mut self.name);
        bound_if_known(&mut self.age, LONGEST);
        // This one may be longer than a name: people have to read all of it.
        if let Some(error) = &mut self.error {
            *error = printable(error).into_owned();
        }
        self.figures.make_harmless();
        self.threads.truncate(usize::from(u16::MAX));
        self.busy.truncate(usize::from(u16::MAX));
        self.threads.iter_mut().for_each(Thread::make_harmless);
    }
}

/// Taken apart without `..`, like all that comes from an agent: whoever adds a field has to
/// decide what can be in it.
impl Thread {
    pub fn make_harmless(&mut self) {
        let Self {
            role: _,
            cpus,
            time,
            others,
            silent,
            figures,
            cause: _,
        } = self;
        cpus.iter_mut().for_each(clean);
        bound_if_known(silent, LONGEST);
        figures.make_harmless();
        if let Some(Time { works, waits }) = time {
            bound(works, 1.0);
            bound(waits, 1.0);
        }
        if let Some(others) = others {
            others.make_harmless();
        }
    }
}

impl Others {
    pub const MOST_USERS: usize = 4;

    fn make_harmless(&mut self) {
        let Self {
            programs,
            interrupts,
            stolen,
            users,
            sibling,
        } = self;
        for part in [programs, interrupts, stolen] {
            bound(part, 1.0);
        }
        users.truncate(Self::MOST_USERS);
        for User { name, part } in users {
            clean(name);
            bound(part, 1.0);
        }
        if let Some(Sibling { cpus, busy }) = sibling {
            clean(cpus);
            bound(busy, 1.0);
        }
    }
}

impl Figures {
    fn make_harmless(&mut self) {
        let Self {
            asked,
            sent,
            done,
            response,
            service,
            unanswered,
            late,
            delays,
            // Whole numbers are only shown.
            in_flight: _,
            waiting: _,
            busy_connections: _,
            too_few_files: _,
            in_flight_limit: _,
            failed,
        } = self;
        let latencies = [response, service].into_iter();
        let latencies = latencies.flat_map(|Quantiles { p50, p90, p99 }| [p50, p90, p99]);
        for value in [asked, sent, done, unanswered].into_iter().chain(latencies) {
            bound_if_known(value, MOST);
        }
        bound_if_known(late, 1.0);
        if let Some(delays) = delays {
            let Delays {
                timer,
                worker,
                tasks,
                connection,
                longest,
            } = delays;
            for delay in [timer, worker, tasks, longest] {
                bound(delay, MOST);
            }
            bound_if_known(connection, MOST);
        }
        // There is one of each kind at most.
        for (_, failed) in failed.iter_mut().flat_map(|failed| &mut failed.0) {
            let Failed { per_sec, total: _ } = failed;
            bound(per_sec, MOST);
        }
    }
}

impl About {
    /// `name` is how the test is called. If it has no name, it is called like its
    /// target.
    pub fn new(config: &TestConfig, name: Option<String>, on_agents: bool) -> Self {
        let target = |target: &String| without_secrets(target).unwrap_or("a target".into());
        let targets = match &config.targets[..] {
            [] => "no target".into(),
            [only] => target(only),
            [first, others @ ..] => format!("{} and {} more", target(first), others.len()),
        };
        let protocol = config.protocol.kind();
        let requests = match (&config.plugin, config.protocol.http()) {
            (Some(plugin), Some(_)) => format!("{} plugin", plugin.plugin_type),
            (Some(plugin), None) => format!("{protocol}, {} plugin", plugin.plugin_type),
            (None, Some(http)) => http.method.clone(),
            (None, None) => protocol.to_string(),
        };
        let (name, what) = match name {
            Some(name) => (name, format!("{requests} {targets}")),
            None => (targets, requests),
        };
        Self {
            name,
            what,
            planned: Some(config.duration.as_secs_f64()),
            warmup: config.warmup.map(|warmup| warmup.as_secs_f64()),
            interval: Some(config.control_interval.as_secs_f64()),
            on_agents,
            needs: Needs::of(config),
            several_targets: number_of_targets(config).is_none_or(|n| n > 1),
            no_answers: gets_no_answers(config),
            is_random: matches!(config.scheduler, SchedulerConfig::Poisson { .. }),
            nodes: BTreeMap::new(),
        }
    }

    /// As for [`Snapshot::make_harmless`].
    pub fn make_harmless(&mut self) {
        clean(&mut self.name);
        clean(&mut self.what);
        bound_if_known(&mut self.planned, LONGEST);
        bound_if_known(&mut self.warmup, LONGEST);
        let nodes = std::mem::take(&mut self.nodes).into_iter();
        let nodes = nodes.map(|(mut name, mut about)| {
            clean(&mut name);
            clean(&mut about.address);
            for note in &mut about.notes {
                *note = printable(note).into_owned();
            }
            (name, about)
        });
        self.nodes = nodes.collect();
    }
}

impl Control {
    fn make_harmless(&mut self) {
        bound(&mut self.wants, MOST);
        if let Some(before) = &mut self.before_pause {
            bound(&mut before.rps, MOST);
        }
        bound_if_known(&mut self.no_increase_for, LONGEST);
        for value in [&mut self.least, &mut self.most] {
            bound_if_known(value, MOST);
        }
        self.held_back_by.iter_mut().for_each(clean);
        self.limits.truncate(MAX_LIMITS);
        for limit in &mut self.limits {
            clean(&mut limit.name);
            clean(&mut limit.metric);
            clean(&mut limit.unit);
            for value in [&mut limit.now, &mut limit.allowed] {
                bound_if_known(value, MOST);
            }
        }
        self.plan.iter_mut().for_each(Plan::make_harmless);
    }

    /// What the controller says about itself, and the rate that somebody holds. `rate`
    /// is the configuration of the test: the controller does not say what its limits are
    /// about.
    pub fn of(view: &ControllerView, rate: &RateConfig) -> (Self, Option<f64>) {
        let held = view.held.then_some(view.held_rps);
        let held = held.map(|rate| rounded(rate.unwrap_or(view.info.current_rps)));
        let mut this = Self::new(view, rate);
        // Names can be as long as the description of a test.
        this.make_harmless();
        (this, held)
    }

    fn new(view: &ControllerView, rate: &RateConfig) -> Self {
        let params = &view.info.params;
        let number = |name: &str| params[name].as_f64().and_then(known);
        let binding = params["binding"].as_str();
        let mut limits: Vec<_> = params["constraints"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        let mut other_limits = 0;
        if limits.len() > MAX_LIMITS {
            other_limits = (limits.len() - MAX_LIMITS) as u64;
            // The one that matters is among those that are left.
            let holds =
                |limit: &&serde_json::Value| binding.is_some() && limit["id"].as_str() == binding;
            if let Some(i) = limits.iter().position(holds) {
                limits.swap(i, i.min(MAX_LIMITS - 1));
            }
            limits.truncate(MAX_LIMITS);
        }
        Self {
            kind: view.info.controller_type,
            wants: rounded(view.info.current_rps),
            before_pause: view.before_pause,
            least: number("min_rps"),
            most: number("max_rps"),
            is_exploring: params["phase"] == "warmup",
            limits: limits
                .into_iter()
                .map(|limit| Limit::new(limit, rate))
                .collect(),
            other_limits,
            held_back_by: binding.map(|name| match name {
                "no-completions" => "no request is answered".into(),
                name => name.into(),
            }),
            no_increase_for: number("cooldown_remaining_secs").filter(|secs| *secs > 0.0),
            plan: Plan::new(params),
        }
    }
}

impl Plan {
    /// From what a controller with steps says about itself in brief.
    fn new(params: &serde_json::Value) -> Option<Self> {
        let steps = params["steps"].as_array()?;
        let number = |name: &str| usize::try_from(params[name].as_u64()?).ok();
        let begins = |i: usize| params["begins_secs"].get(i);
        let near = steps.iter().take(MAX_STEPS).enumerate();
        let near: Vec<_> = near
            .filter_map(|(i, step)| {
                let begins = begins(i).unwrap_or(&step["offset_secs"]);
                Some((begins.as_f64(), step["rps"].as_f64()?))
            })
            .collect();
        let most = near.iter().map(|step| step.1).fold(0.0, f64::max);
        Some(Self {
            count: number("step_count").unwrap_or(steps.len()),
            current: number("current_step_index")?,
            most: params["highest_rps"].as_f64().unwrap_or(most),
            first: number("first_step_index").unwrap_or(0),
            near,
        })
    }

    fn make_harmless(&mut self) {
        self.near.truncate(MAX_STEPS);
        for (at, rate) in &mut self.near {
            at.iter_mut().for_each(|at| bound(at, LONGEST));
            bound(rate, MOST);
        }
        bound(&mut self.most, MOST);
        self.first = self.first.min(MOST as usize);
        // Whatever it says, these are there.
        self.count = self
            .count
            .clamp(self.first + self.near.len(), 2 * MOST as usize);
        self.current = self.current.min(self.count);
    }
}

impl Limit {
    fn new(constraint: &serde_json::Value, rate: &RateConfig) -> Self {
        let name = constraint["id"].as_str().unwrap_or("?").to_string();
        let state = &constraint["state"];
        let metric = metric_of(&name, rate);
        let is_lowest = metric.is_some_and(is_bad_when_low);
        let (metric, unit, scale) = metric.map_or(("?".into(), "", 1.0), describe);
        let number = |name: &str| known(state[name].as_f64()? * scale);
        Self {
            name,
            metric,
            unit: unit.into(),
            now: number("smoothed"),
            allowed: number("limit").or_else(|| number("target")),
            is_goal: state["target"].is_number(),
            is_lowest,
        }
    }
}

fn metric_of<'a>(id: &str, rate: &'a RateConfig) -> Option<&'a MetricRef> {
    let RateConfig::Adaptive { constraints, .. } = rate else {
        return None;
    };
    constraints.iter().find_map(|constraint| {
        let (name, metric) = match constraint {
            ConstraintConfig::Threshold(c) => (&c.id, &c.metric),
            ConstraintConfig::Setpoint(c) => (&c.id, &c.metric),
        };
        (name == id).then_some(metric)
    })
}

fn is_bad_when_low(metric: &MetricRef) -> bool {
    let MetricRef::External(signal) = metric else {
        return false;
    };
    signal.direction == SignalDirection::LowerIsWorse
}

/// What a limit is about, its unit, and what to multiply its values with.
fn describe(metric: &MetricRef) -> (String, &'static str, f64) {
    let (name, unit, scale) = match metric {
        MetricRef::External(signal) => return (signal.name.clone(), "", 1.0),
        MetricRef::Internal(metric) => match metric {
            InternalMetric::LatencyP50 => ("p50 response time", "ms", 1.0),
            InternalMetric::LatencyP90 => ("p90 response time", "ms", 1.0),
            InternalMetric::LatencyP99 => ("p99 response time", "ms", 1.0),
            InternalMetric::ErrorRate => ("requests that fail", "%", 1.0),
            InternalMetric::ThroughputSend => ("data sent", "Mbit/s", 1.0),
            InternalMetric::ThroughputRecv => ("data received", "Mbit/s", 1.0),
            // The configuration has parts of 1.
            InternalMetric::TimeoutFraction => ("requests that time out", "%", 100.0),
            InternalMetric::InFlightDropFraction => ("not sent, too many waiting", "%", 100.0),
        },
    };
    (name.into(), unit, scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::{
        HttpProtocolConfig, PluginConfig, PluginType, TcpProtocolConfig, UdpProtocolConfig,
        ValueDistribution,
    };
    use serde_json::json;

    fn seconds(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn every_failure_is_shown_as_what_it_is() {
        let counts = |factor: u64| Counts {
            requests: 100 * factor,
            // 5 more than all that is known.
            errors: 15 * factor,
            rejected: factor,
            not_connected: 2 * factor,
            timeouts: 3 * factor,
            client_errors: 4 * factor,
            in_flight_drops: 6 * factor,
            generator_errors: 7 * factor,
            ..Default::default()
        };
        let (window, total) = (counts(1), counts(10));
        let shown = failures(1.0, &window, 8, Some((&total, 80)));
        let expected = [
            (Kind::Rejected, 1),
            (Kind::TimedOut, 3),
            (Kind::NoConnection, 2),
            (Kind::Broken, 5),
            (Kind::FailedHere, 4),
            (Kind::Dropped, 8),
            (Kind::NotSent, 6),
            (Kind::NotGenerated, 7),
        ];
        let expected = expected.map(|(kind, n)| {
            let (per_sec, total) = (n as f64, 10 * n);
            (kind, Failed { per_sec, total })
        });
        assert_eq!(shown, expected.into_iter().collect());
    }

    /// So many requests, and so many connections, of which some wait for one.
    fn in_flight(requests: u64, connections: Option<(u64, u64)>) -> InFlight {
        InFlight {
            requests,
            connections: connections.map(|(open, waiting)| ConnectionUse {
                open,
                waiting,
                ..Default::default()
            }),
        }
    }

    /// 2 s in which 300 requests were due.
    fn figures(window: &MetricsSummary, saturation: &SaturationInfo, counts: Counts) -> Figures {
        let now = window.in_flight.map(|requests| in_flight(requests, None));
        between(
            Needs::Unknown,
            [in_flight(10, None).into(), now],
            window,
            saturation,
            counts,
        )
    }

    fn between(
        needs: Needs,
        [in_flight_before, in_flight]: [Option<InFlight>; 2],
        window: &MetricsSummary,
        saturation: &SaturationInfo,
        counts: Counts,
    ) -> Figures {
        Figures::new(&Measured {
            length: seconds(2),
            due: Some(300.0),
            needs,
            counts,
            totals: Counts {
                rejected: 70,
                timeouts: 9,
                errors: 79,
                requests: 5_000,
                ..Default::default()
            },
            dropped_total: 0,
            in_flight_before,
            in_flight,
            window,
            saturation,
        })
    }

    #[test]
    fn what_was_not_measured_is_unknown() {
        let empty = figures(
            &MetricsSummary::default(),
            &SaturationInfo::default(),
            Counts::default(),
        );
        assert_eq!((empty.asked, empty.done), (Some(150.0), Some(0.0)));
        // No worker has said how many are in flight.
        assert_eq!((empty.sent, empty.in_flight), (None, None));
        assert_eq!((empty.late, empty.delays), (None, None));
        assert!(empty.response.is_unknown() && empty.service.is_unknown());
        assert_eq!(
            (empty.in_flight_limit, empty.failed_by_target()),
            (None, None)
        );
        assert_eq!(empty.achieved(), None);
        let nothing = Figures::default();
        assert_eq!(nothing.failed(Kind::Rejected), None);
    }

    #[test]
    fn a_slow_target_does_not_make_the_load_look_lower() {
        let window = MetricsSummary {
            total_requests: 100,
            in_flight: Some(214),
            latency_p99_ns: Some(1_234_567_890),
            service_time_p99_ns: Some(20_000_000),
            ..Default::default()
        };
        let saturation = SaturationInfo {
            delayed_request_ratio: 0.25,
            worker_delay_mean_ns: 1_500_000,
            scheduling_delay_max_ns: 9_000_000,
            in_flight_capacity: 4096,
            backpressure_drops: 6,
            ..Default::default()
        };
        let counts = Counts {
            requests: 100,
            errors: 34,
            rejected: 20,
            timeouts: 10,
            client_errors: 4,
            not_issued: 4,
            ..Default::default()
        };
        let figures = figures(&window, &saturation, counts);
        // 96 were sent and have an outcome, and 204 more wait for one.
        assert_eq!((figures.sent, figures.done), (Some(150.0), Some(50.0)));
        assert_eq!(figures.achieved(), Some(1.0));
        assert_eq!(figures.response.p99, Some(1234.57));
        assert_eq!(figures.service.p99, Some(20.0));
        assert_eq!(figures.late, Some(0.25));
        let delays = figures.delays.unwrap();
        assert_eq!((delays.worker, delays.longest), (1.5, 9.0));
        assert_eq!(figures.in_flight_limit, Some(4096));

        let failed = |kind| {
            let failed = figures.failed(kind).unwrap();
            (failed.per_sec, failed.total)
        };
        assert_eq!(failed(Kind::Rejected), (10.0, 70));
        assert_eq!(failed(Kind::TimedOut), (5.0, 9));
        assert_eq!(failed(Kind::Dropped), (3.0, 0));
        assert_eq!(failed(Kind::Broken), (0.0, 0));
        assert_eq!(figures.failed_by_target(), Some(0.3));
    }

    #[test]
    fn a_worker_has_the_same_figures() {
        let mut window = WorkerWindow::default();
        window.counts.requests = 50;
        window.counts.connection_wait_ns = 200_000_000;
        window.dropped = 4;
        window.task_delay_sum_ns = 100_000_000;
        window.delayed = 25;
        window.response_p99_ns = Some(7_000_000);
        window.in_flight = Some(3);
        let mut of = |before, connections| {
            window.connections = in_flight(0, connections).connections;
            Figures::of_worker(
                &window,
                seconds(2),
                Some(26.0),
                Needs::Connection,
                Some(before),
            )
        };
        let figures = of(in_flight(1, None), None);
        assert_eq!((figures.asked, figures.sent), (Some(26.0), Some(26.0)));
        assert_eq!((figures.late, figures.response.p99), (Some(0.5), Some(7.0)));
        let delays = figures.delays.unwrap();
        assert_eq!((delays.tasks, delays.connection), (2.0, Some(4.0)));
        let dropped = figures.failed(Kind::Dropped).unwrap();
        assert_eq!((dropped.per_sec, dropped.total), (2.0, 0));
        assert_eq!(figures.waiting, None);
        let figures = of(in_flight(1, Some((1, 0))), Some((2, 1)));
        assert_eq!((figures.sent, figures.waiting), (Some(25.5), Some(1)));
        assert_eq!(figures.delays.unwrap().connection, Some(4.0));
        // None waited at the beginning.
        assert_eq!(figures.busy_connections, None);
        let figures = of(in_flight(2, Some((1, 1))), Some((1, 2)));
        assert_eq!(
            (figures.sent, figures.busy_connections),
            (Some(25.0), Some(1))
        );
        let nothing = WorkerWindow::default();
        let silent = Figures::of_worker(&nothing, seconds(2), None, Needs::Connection, None);
        assert_eq!(
            (silent.late, silent.sent, silent.done, silent.waiting),
            (None, None, Some(0.0), None)
        );
    }

    /// Nobody knows how many wait for a stream of HTTP/2, but each request says how long it has
    /// waited for a connection.
    #[test]
    fn requests_over_http2_can_wait_for_a_connection_too() {
        let use_of = |waiting| InFlight {
            requests: 214,
            connections: Some(ConnectionUse {
                open: 10,
                waiting,
                has_streams: true,
                ..Default::default()
            }),
        };
        let counts = Counts {
            requests: 100,
            connection_wait_ns: 700_000_000,
            ..Default::default()
        };
        let window = MetricsSummary {
            total_requests: 100,
            ..Default::default()
        };
        let known = |waiting| {
            let both = [Some(use_of(100)), Some(use_of(waiting))];
            let saturation = SaturationInfo::default();
            let f = between(Needs::Stream, both, &window, &saturation, counts);
            let wait = f.delays.unwrap().connection;
            (f.sent, f.waiting, wait, f.busy_connections)
        };
        assert_eq!(known(204), (Some(0.0), Some(204), Some(7.0), None));
        assert_eq!(known(150), (Some(25.0), Some(150), Some(7.0), None));
        assert_eq!(known(0).1, None);
    }

    #[test]
    fn a_request_without_a_connection_is_not_sent() {
        let window = MetricsSummary {
            total_requests: 100,
            in_flight: Some(214),
            ..Default::default()
        };
        let counts = Counts {
            requests: 100,
            errors: 20,
            client_errors: 20,
            unanswered: 20,
            connection_wait_ns: 700_000_000,
            ..Default::default()
        };
        let of_counts = |counts, before, now| {
            let now = Some(in_flight(214, now));
            let saturation = SaturationInfo::default();
            between(
                Needs::Connection,
                [Some(before), now],
                &window,
                &saturation,
                counts,
            )
        };
        let of = |before, now| of_counts(counts, before, now);
        let known = |f: &Figures| (f.sent, f.waiting, f.busy_connections);
        // 10 were in flight at the beginning, and all of them had a connection. Those that
        // failed never got one.
        let few = of(in_flight(10, Some((10, 0))), Some((40, 174)));
        assert_eq!(known(&few), (Some(55.0), Some(174), None));
        assert_eq!(few.unanswered_part(), Some(0.2));
        assert_eq!(few.delays.unwrap().connection, Some(7.0));
        let enough = of(in_flight(10, Some((10, 0))), Some((214, 0)));
        assert_eq!(known(&enough), (Some(142.0), Some(0), None));
        // Then, some waited all the time.
        let was_full = in_flight(12, Some((10, 2)));
        let full = of(was_full, Some((10, 204)));
        assert_eq!(known(&full), (Some(40.0), Some(204), Some(10)));
        // Connections to another target are free, or one is just between two requests.
        assert_eq!(of(was_full, Some((20, 204))).busy_connections, None);
        assert_eq!(of(was_full, Some((21, 194))).busy_connections, Some(21));
        assert_eq!(
            of(in_flight(7, Some((10, 2))), Some((10, 204))).busy_connections,
            None
        );
        // If many time out, some of them may never have had one.
        let mostly_unanswered = |timeouts| {
            let counts = Counts { timeouts, ..counts };
            of_counts(counts, was_full, Some((10, 204))).busy_connections
        };
        assert_eq!(mostly_unanswered(1), Some(10));
        assert_eq!(mostly_unanswered(2), None);
        // An agent of another release does not say how many wait, only how long they have.
        let unknown = of(in_flight(10, None), None);
        assert_eq!(known(&unknown), (Some(142.0), None, None));
        assert_eq!(unknown.delays.unwrap().connection, Some(7.0));

        let whole = |parts: [&Figures; 2]| {
            let whole = Figures::sum(&parts, Quantiles::default(), Quantiles::default());
            assert_eq!(whole.in_flight, Some(428));
            assert_eq!(whole.unanswered_part(), Some(0.2));
            whole
        };
        let sum = |parts| {
            let whole = whole(parts);
            (whole.waiting, whole.busy_connections)
        };
        assert_eq!(sum([&full, &full]), (Some(408), Some(20)));
        assert_eq!(sum([&full, &enough]), (Some(204), None));
        // At least.
        assert_eq!(sum([&full, &unknown]), (Some(204), None));
        assert_eq!(sum([&enough, &unknown]), (None, None));
        let mean = |parts| whole(parts).delays.unwrap().connection;
        assert_eq!(mean([&full, &enough]), Some(7.0));
        let mut untold = full.clone();
        untold.delays.as_mut().unwrap().connection = None;
        assert_eq!(mean([&full, &untold]), None);
        // More connections help one of them as long as it has the files for them.
        let too_few = Figures {
            too_few_files: true,
            ..full.clone()
        };
        let lack_files = |parts| whole(parts).too_few_files;
        assert!(lack_files([&too_few, &too_few]) && lack_files([&too_few, &enough]));
        assert!(!lack_files([&too_few, &full]) && !lack_files([&enough, &enough]));
    }

    #[test]
    fn a_datagram_that_was_given_up_may_have_been_sent() {
        let window = MetricsSummary {
            total_requests: 100,
            in_flight: Some(214),
            ..Default::default()
        };
        let of = |given_up| {
            let counts = Counts {
                requests: 100,
                errors: given_up,
                client_errors: given_up,
                not_issued: 4,
                ..Default::default()
            };
            let before = in_flight(11, Some((10, 1)));
            let in_flight = [Some(before), Some(in_flight(214, Some((10, 204))))];
            let saturation = SaturationInfo::default();
            let f = between(Needs::UdpSocket, in_flight, &window, &saturation, counts);
            (f.sent, f.waiting, f.busy_connections)
        };
        // Those that were not issued are certain, and of the other 16 nobody knows.
        assert_eq!(of(20), (Some(48.0), Some(204), None));
        assert_eq!(of(1), (Some(48.0), Some(204), Some(10)));
    }

    #[test]
    fn the_limit_on_open_files_can_be_what_holds_requests_back() {
        let mut now = in_flight(100, Some((80, 20)));
        assert!(!now.lacks_files());
        now.connections.as_mut().unwrap().at_file_limit = true;
        assert!(now.lacks_files());
    }

    #[test]
    fn targets_with_the_same_host_share_their_connections() {
        let several = |targets: &[&str], change: fn(&mut TestConfig)| {
            let mut config = TestConfig {
                targets: targets.iter().map(|target| target.to_string()).collect(),
                ..Default::default()
            };
            change(&mut config);
            About::new(&config, None, false).several_targets
        };
        let one = ["http://target:80/a", "http://target:80/b?c=://d"];
        assert!(!several(&one, |_| ()));
        for other in [
            "http://other:80",
            "http://target:81/a",
            "https://target:80/a",
        ] {
            assert!(several(&[one[0], other], |_| ()), "{other}");
        }
        let tcp = |config: &mut TestConfig| {
            config.protocol = ProtocolConfig::Tcp(Default::default());
        };
        assert!(!several(&["tcp://a:1", "a:1"], tcp));
        // A plugin can send to any target.
        assert!(several(&one[..1], |config| {
            config.plugin = Some(PluginConfig {
                plugin_type: PluginType::Lua,
                source: Vec::new(),
                limits: Default::default(),
            });
        }));
    }

    fn of_protocol(protocol: ProtocolConfig) -> TestConfig {
        TestConfig {
            protocol,
            ..Default::default()
        }
    }

    fn udp(change: impl FnOnce(&mut UdpProtocolConfig)) -> TestConfig {
        let mut udp = UdpProtocolConfig::default();
        change(&mut udp);
        of_protocol(ProtocolConfig::Udp(udp))
    }

    fn tcp(change: impl FnOnce(&mut TcpProtocolConfig)) -> TestConfig {
        let mut tcp = TcpProtocolConfig::default();
        change(&mut tcp);
        of_protocol(ProtocolConfig::Tcp(tcp))
    }

    #[test]
    fn the_kind_of_a_test_says_what_can_be_known() {
        let about = |config: &TestConfig| About::new(config, None, false);
        let needs = |config: &TestConfig| about(config).needs;
        let http = |http_version| {
            of_protocol(ProtocolConfig::Http(HttpProtocolConfig {
                http_version,
                ..Default::default()
            }))
        };
        assert_eq!(needs(&http(HttpVersion::Http1)), Needs::Connection);
        assert_eq!(needs(&http(HttpVersion::Http2)), Needs::Stream);
        assert_eq!(needs(&http(HttpVersion::Http2c)), Needs::Stream);
        assert_eq!(needs(&http(HttpVersion::Auto)), Needs::Unknown);
        assert_eq!(needs(&tcp(|_| ())), Needs::Connection);
        let redis = of_protocol(ProtocolConfig::Redis(Default::default()));
        assert_eq!(needs(&redis), Needs::Connection);
        assert_eq!(needs(&udp(|_| ())), Needs::UdpSocket);
        let sequenced = udp(|udp| udp.matching = UdpMatching::Sequenced);
        assert_eq!(needs(&sequenced), Needs::Nothing);
        let dns = of_protocol(ProtocolConfig::Dns(Default::default()));
        assert_eq!(needs(&dns), Needs::DnsSocket);

        // What is written and never answered.
        let no_answers = |config: &TestConfig| about(config).no_answers;
        assert!(no_answers(&udp(|udp| udp.expect_response = false)));
        assert!(no_answers(&tcp(|tcp| tcp.expect_response = false)));
        let exchange = |mode, size| {
            tcp(move |tcp| {
                tcp.mode = mode;
                tcp.response_size = ValueDistribution::Fixed(size);
            })
        };
        for (mode, size, answers) in [
            (TcpTestMode::Echo, 0, true),
            (TcpTestMode::RR, 1, true),
            (TcpTestMode::RR, 0, false),
            (TcpTestMode::CRR, 0, false),
            (TcpTestMode::Source, 1, true),
            (TcpTestMode::Sink, 0, false),
            // What comes back there belongs to no request.
            (TcpTestMode::Bidir, 1, false),
        ] {
            assert_eq!(no_answers(&exchange(mode, size)), !answers, "{mode} {size}");
        }
        assert!(![udp(|_| ()), dns, redis, http(HttpVersion::Http1)]
            .iter()
            .any(no_answers));

        let targets = |targets: &[&str]| TestConfig {
            targets: targets.iter().map(|target| target.to_string()).collect(),
            ..Default::default()
        };
        assert!(!about(&targets(&["http://a/1", "http://a/2"])).several_targets);
        assert!(about(&targets(&["http://a/1", "http://b/1"])).several_targets);

        let random = TestConfig {
            scheduler: SchedulerConfig::Poisson { seed: None },
            ..Default::default()
        };
        assert!(about(&random).is_random && !about(&tcp(|_| ())).is_random);
        // A leader of an earlier release says nothing about this.
        let json = json!({"name": "a", "what": "b", "on_agents": true});
        let earlier: About = serde_json::from_value(json).unwrap();
        assert_eq!((earlier.needs, earlier.is_random), (Needs::Unknown, false));
    }

    #[test]
    fn a_whole_has_the_figures_of_its_parts() {
        let part = |done: f64, late: f64, rejected: Failed| Figures {
            asked: Some(done + 10.0),
            sent: Some(done + 5.0),
            done: Some(done),
            late: Some(late),
            delays: Some(Delays {
                timer: late,
                longest: 100.0 * late,
                ..Default::default()
            }),
            in_flight: Some(3),
            in_flight_limit: Some(64),
            failed: Some([(Kind::Rejected, rejected)].into_iter().collect()),
            ..Default::default()
        };
        let failed = |per_sec, total| Failed { per_sec, total };
        let (busy, idle) = (
            part(300.0, 0.1, failed(2.0, 9)),
            part(100.0, 0.5, failed(1.0, 1)),
        );
        let p99 = |p99| Quantiles {
            p99: Some(p99),
            ..Default::default()
        };
        let whole = Figures::sum(&[&busy, &idle], p99(9.0), p99(8.0));
        assert_eq!(
            (whole.asked, whole.sent, whole.done),
            (Some(420.0), Some(410.0), Some(400.0))
        );
        // Three of four requests were sent by the first one.
        assert_eq!(whole.late, Some(0.2));
        let delays = whole.delays.unwrap();
        assert_eq!((delays.timer, delays.longest), (0.2, 50.0));
        assert_eq!(
            (whole.in_flight, whole.in_flight_limit),
            (Some(6), Some(128))
        );
        assert_eq!(
            (whole.response.p99, whole.service.p99),
            (Some(9.0), Some(8.0))
        );
        assert_eq!(whole.failed(Kind::Rejected), Some(failed(3.0, 10)));

        // One is lost, and of another one nothing is known yet.
        let parts = [&busy, &idle.only_totals(), &Figures::default()];
        let whole = Figures::sum(&parts, p99(9.0), p99(8.0));
        assert_eq!((whole.done, whole.in_flight), (Some(300.0), Some(3)));
        assert_eq!(whole.asked, Some(310.0));
        assert_eq!(whole.failed(Kind::Rejected), Some(failed(2.0, 10)));
        // The other one should have sent something.
        let silent = Figures {
            asked: Some(110.0),
            ..idle.only_totals()
        };
        let whole = Figures::sum(&[&busy, &silent], p99(9.0), p99(8.0));
        let rates = (whole.asked, whole.sent, whole.done);
        assert_eq!(rates, (Some(420.0), Some(305.0), Some(300.0)));
        // What one does not know, nobody knows of all.
        let mut odd = idle.clone();
        odd.asked = None;
        assert_eq!(Figures::sum(&[&busy, &odd], p99(1.0), p99(1.0)).asked, None);
        let nothing = Figures::sum(&[&idle.only_totals()], p99(1.0), p99(1.0));
        assert_eq!(nothing, idle.only_totals());
        assert_eq!(Figures::sum(&[], p99(1.0), p99(1.0)), Figures::default());
    }

    #[test]
    fn a_test_is_described_without_its_secrets() {
        fn about(targets: &[&str], name: Option<&str>) -> [String; 2] {
            let config = TestConfig {
                targets: targets.iter().map(|target| target.to_string()).collect(),
                warmup: Some(seconds(5)),
                ..Default::default()
            };
            let about = About::new(&config, name.map(String::from), false);
            assert_eq!((about.warmup, about.interval), (Some(5.0), Some(3.0)));
            [about.name, about.what]
        }
        let [name, what] = about(&["https://shop.example/cart?key=hunter2"], None);
        assert_eq!((&*name, &*what), ("https://shop.example/...", "GET"));
        let two = ["https://shop.example", "https://b.example"];
        let [name, what] = about(&two, Some("soak"));
        assert_eq!(name, "soak");
        assert_eq!(what, "GET https://shop.example and 1 more");
        for odd in ["https://me:hunter2@shop.example/", "http:/me:hunter2@a", ""] {
            assert_eq!(about(&[odd], None)[0], "a target");
        }
    }

    #[test]
    fn numbers_have_six_digits() {
        for (value, expected) in [
            (0.0, 0.0),
            (1234.56789, 1234.57),
            (0.000123456789, 0.000123457),
            (98_765_432.1, 98_765_400.0),
            (-1.23456789, -1.23457),
            (f64::INFINITY, f64::INFINITY),
        ] {
            assert_eq!(rounded(value), expected, "{value}");
        }
        for extreme in [f64::MAX, f64::MIN_POSITIVE, 5e-324] {
            assert!(rounded(extreme).is_finite(), "{extreme}");
        }
        assert_eq!(known(f64::NAN), None);
        assert_eq!(known(-1.0), Some(0.0));
    }

    fn view(kind: ControllerType, params: serde_json::Value) -> ControllerView {
        ControllerView {
            info: netanvil_types::ControllerInfo {
                controller_type: kind,
                current_rps: 1000.0,
                editable_actions: vec![],
                params,
            },
            held: false,
            held_rps: None,
            before_pause: None,
        }
    }

    #[test]
    fn limits_say_what_they_are_about() {
        let rate: RateConfig = serde_json::from_value(json!({
            "type": "Adaptive",
            "bounds": {"min_rps": 10.0, "max_rps": 5000.0},
            "constraints": [
                {"type": "Threshold", "id": "latency", "metric": "LatencyP99", "threshold": 200.0},
                {"type": "Threshold", "id": "timeouts", "metric": "TimeoutFraction",
                 "threshold": 0.02},
                {"type": "Setpoint", "id": "load", "metric": {"name": "cpu"}, "target": 70.0},
                {"type": "Threshold", "id": "idle", "threshold": 20.0,
                 "metric": {"name": "idle", "direction": "LowerIsWorse"}},
            ],
        }))
        .unwrap();
        let params = json!({
            "phase": "warmup", "min_rps": 10.0, "max_rps": 5000.0,
            "constraints": [
                {"id": "latency", "class": "x", "state": {"severity": 0.5, "limit": 200.0,
                 "smoothed": 100.0}},
                {"id": "timeouts", "class": "x", "state": {"severity": 0.0}},
                {"id": "load", "class": "x", "state": {"target": 70.0, "smoothed": 35.5}},
                {"id": "idle", "class": "x", "state": {"limit": 20.0, "smoothed": 50.0}},
                {"id": "unheard of", "class": "x", "state": {"limit": 3.0}},
            ],
            "binding": "latency", "in_cooldown": true, "cooldown_remaining_secs": 4.5,
        });
        let (control, _) = Control::of(&view(ControllerType::Arbiter, params), &rate);
        assert_eq!((control.least, control.most), (Some(10.0), Some(5000.0)));
        assert_eq!(control.held_back_by.as_deref(), Some("latency"));
        assert_eq!(control.no_increase_for, Some(4.5));
        assert!(control.is_exploring);
        let limits: Vec<_> = control
            .limits
            .iter()
            .map(|l| (&*l.metric, &*l.unit, l.now, l.allowed, l.is_goal))
            .collect();
        assert_eq!(
            limits,
            [
                ("p99 response time", "ms", Some(100.0), Some(200.0), false),
                ("requests that time out", "%", None, None, false),
                ("cpu", "", Some(35.5), Some(70.0), true),
                ("idle", "", Some(50.0), Some(20.0), false),
                ("?", "", None, Some(3.0), false),
            ]
        );
        // Of what is to stay above 20, 50 is more than enough. A goal has no limit.
        let used: Vec<_> = control.limits.iter().map(Limit::used).collect();
        assert_eq!(used, [Some(0.5), None, None, Some(0.4), None]);
        let mut idle = control.limits[3].clone();
        idle.now = Some(0.0);
        assert_eq!(idle.used(), Some(1000.0));
    }

    /// They are in every snapshot, and a leader keeps hundreds of these.
    #[test]
    fn many_rules_and_long_names_do_not_make_it_large() {
        let rate = RateConfig::Static { rps: 1.0 };
        let name = |n: usize| format!("{n} {}", "x".repeat(1_000));
        let limit = |n| json!({"id": name(n), "class": "x", "state": {"limit": 1.0}});
        let control = |count, binding: Option<usize>| {
            let limits: Vec<_> = (0..count).map(limit).collect();
            let params = json!({"constraints": limits, "binding": binding.map(name)});
            Control::of(&view(ControllerType::Arbiter, params), &rate).0
        };
        let many = control(5_000, Some(4_321));
        assert!(serde_json::to_string(&many).unwrap().len() < 40_000);
        assert_eq!((many.limits.len(), many.other_limits), (100, 4_900));
        // The one that somebody looks for is there.
        let held_back_by = many.held_back_by.unwrap();
        assert!(held_back_by.starts_with("4321 "));
        assert_eq!(many.limits[99].name, held_back_by);
        assert!(many.limits[98].name.starts_with("98 "));
        for binding in [None, Some(3)] {
            let few = control(100, binding);
            assert_eq!((few.limits.len(), few.other_limits), (100, 0));
            assert!(few.limits[99].name.starts_with("99 "));
        }
    }

    #[test]
    fn a_plan_says_which_part_of_it_this_is() {
        let rate = RateConfig::Static { rps: 1.0 };
        let steps = |numbers: std::ops::Range<u64>| {
            let step = |n| json!({"offset_secs": n as f64, "rps": n as f64 / 2.0});
            numbers.map(step).collect::<Vec<_>>()
        };
        let plan = |params| {
            Control::of(&view(ControllerType::Step, params), &rate)
                .0
                .plan
        };
        let part = plan(json!({
            "current_step_index": 7_050, "first_step_index": 7_000, "step_count": 86_400,
            "highest_rps": 9_000.0, "steps": steps(7_000..7_100),
        }));
        let part = part.unwrap();
        assert_eq!(
            (part.count, part.current, part.first),
            (86_400, 7_050, 7_000)
        );
        assert_eq!((part.most, part.near.len()), (9_000.0, 100));
        assert_eq!(part.near[50], (Some(7_050.0), 3_525.0));
        // All of a short one.
        let all = plan(json!({
            "current_step_index": 1, "steps": steps(0..3), "begins_secs": [null, 9.0, 10.0],
        }));
        let expected = Plan {
            count: 3,
            current: 1,
            most: 1.0,
            first: 0,
            near: vec![(None, 0.0), (Some(9.0), 0.5), (Some(10.0), 1.0)],
        };
        assert_eq!(all, Some(expected));
        assert_eq!(plan(json!({"rps": 3.0})), None);
        // Whatever somebody else says, there is nothing to stumble over.
        let mut odd = Plan {
            count: 0,
            current: usize::MAX,
            most: f64::NAN,
            first: usize::MAX,
            near: vec![(Some(f64::MAX), -1.0); 1_000],
        };
        odd.make_harmless();
        assert_eq!(
            (odd.most, odd.near.len(), odd.near[0]),
            (0.0, 100, (Some(LONGEST), 0.0))
        );
        assert_eq!((odd.count, odd.current), (odd.first + 100, odd.first + 100));
    }

    #[test]
    fn a_held_rate_is_not_that_of_the_controller() {
        let fixed = RateConfig::Static { rps: 1000.0 };
        let mut view = view(ControllerType::Static, json!({"rps": 1000.0}));
        view.held = true;
        view.held_rps = Some(0.0);
        // Somebody goes on with this one, so it has all its digits.
        let before = BeforePause {
            rps: 1234.5678,
            held: true,
        };
        view.before_pause = Some(before);
        let (control, held) = Control::of(&view, &fixed);
        assert_eq!((control.wants, held), (1000.0, Some(0.0)));
        assert_eq!(control.before_pause, Some(before));
        // What `GET /controller` answers stays as it was.
        assert_eq!(
            serde_json::to_value(&view).unwrap()["before_pause"],
            json!(null)
        );
        view.held = false;
        assert_eq!(Control::of(&view, &fixed), (control, None));
    }

    #[test]
    fn threads_are_known_by_their_names() {
        assert_eq!(Role::of_thread("netanvil-timer"), Some(Role::Timer));
        assert_eq!(Role::of_thread("netanvil-io-12"), Some(Role::Worker(12)));
        for other in ["netanvil-io-", "netanvil-api", "tokio", ""] {
            assert_eq!(Role::of_thread(other), None, "{other}");
        }
        assert_eq!(Role::Worker(3).to_string(), "worker 3");
    }

    /// A snapshot with something in each field.
    fn full() -> Snapshot {
        let figures = Figures {
            asked: Some(1.0),
            failed: Some([(Kind::NotSent, Failed::default())].into_iter().collect()),
            ..Default::default()
        };
        let bad = || "a\x1b[2J".to_string();
        Snapshot {
            held: Some(0.0),
            signals: Signals {
                target: vec![ServerSignal::Errors],
                client: vec![ClientSignal::LateStarts],
            },
            control: Some(Control {
                kind: ControllerType::Step,
                wants: 1.0,
                before_pause: Some(BeforePause {
                    rps: 2.0,
                    held: true,
                }),
                least: None,
                most: None,
                is_exploring: false,
                limits: vec![Limit {
                    name: bad(),
                    metric: bad(),
                    unit: bad(),
                    now: None,
                    allowed: None,
                    is_goal: true,
                    is_lowest: true,
                }],
                other_limits: 1,
                held_back_by: Some(bad()),
                no_increase_for: None,
                plan: Some(Plan {
                    count: 9,
                    current: 4,
                    most: 3.0,
                    first: 4,
                    near: vec![(Some(1.0), 2.0), (None, 3.0)],
                }),
            }),
            nodes: vec![Node {
                name: bad(),
                state: State::Lost,
                error: Some(bad()),
                figures: figures.clone(),
                busy: vec![Some(3), None],
                threads: vec![Thread {
                    role: Role::Worker(1),
                    cpus: Some(bad()),
                    time: Some(Time::default()),
                    others: Some(Others {
                        users: vec![User {
                            name: bad(),
                            part: 0.5,
                        }],
                        sibling: Some(Sibling {
                            cpus: bad(),
                            busy: 0.5,
                        }),
                        ..Default::default()
                    }),
                    silent: Some(3.0),
                    figures: figures.clone(),
                    cause: Some(Cause::CpuTaken(By::Quota)),
                }],
                ..Default::default()
            }],
            figures,
            ..Default::default()
        }
    }

    #[test]
    fn a_snapshot_survives_the_journey() {
        let sent = full();
        let json = serde_json::to_string(&sent).unwrap();
        assert_eq!(serde_json::from_str::<Snapshot>(&json).unwrap(), sent);
        // An older release leaves out what it does not know.
        let old = json!({
            "number": 1, "at": 2.0, "interval": 3.0, "phase": "running", "figures": {}, "nodes": [],
        });
        let old: Snapshot = serde_json::from_value(old).unwrap();
        assert_eq!(
            (old.phase, old.figures),
            (Phase::Running, Figures::default())
        );
    }

    #[test]
    fn no_number_is_beyond_all_bounds() {
        let mut snapshot = full();
        let node = &mut snapshot.nodes[0];
        node.figures.done = Some(f64::MAX);
        node.figures.late = Some(-3.0);
        node.figures.response.p90 = Some(f64::INFINITY);
        node.threads[0].time = Some(Time {
            works: 1e18,
            waits: f64::NAN,
        });
        let user = User {
            name: "ä".repeat(1_000),
            part: 7.0,
        };
        node.threads[0].others.as_mut().unwrap().users = vec![user; 100];
        let control = snapshot.control.as_mut().unwrap();
        control.before_pause.as_mut().unwrap().rps = f64::MAX;
        snapshot.make_harmless();
        let before = snapshot.control.as_ref().unwrap().before_pause;
        assert_eq!(before.map(|before| before.rps), Some(1e15));
        let node = &snapshot.nodes[0];
        assert_eq!(node.figures.done, Some(1e15));
        // What is no number is not known, which is not the same as 0.
        assert_eq!(
            (node.figures.late, node.figures.response.p90),
            (Some(0.0), None)
        );
        let time = node.threads[0].time.unwrap();
        assert_eq!((time.works, time.waits), (1.0, 0.0));
        let users = &node.threads[0].others.as_ref().unwrap().users;
        assert_eq!((users.len(), users[0].part), (4, 1.0));
        assert_eq!(users[0].name, "ä".repeat(100) + "…");
    }

    #[test]
    fn a_few_threads_in_trouble_are_kept_of_a_moment_that_is_over() {
        // Each of these nodes has four workers, of which so many are in trouble.
        let node = |in_trouble: u16| Node {
            threads: (0..4)
                .map(|n| Thread {
                    role: Role::Worker(n),
                    cause: (n < in_trouble).then_some(Cause::Unclear),
                    ..full().nodes[0].threads[0].clone()
                })
                .collect(),
            busy: vec![Some(50); 4],
            ..Default::default()
        };
        let left = |in_trouble: &[u16]| {
            let mut snapshot = Snapshot {
                nodes: in_trouble.iter().copied().map(node).collect(),
                ..Default::default()
            };
            snapshot.forget_threads();
            let nodes = snapshot.nodes.into_iter();
            let nodes = nodes.map(|node| (node.threads.len(), node.knows_threads()));
            nodes.collect::<Vec<_>>()
        };
        assert_eq!(left(&[2, 0]), [(2, true), (0, true)]);
        let mut all = [4; 18];
        all[16..].fill(0);
        assert_eq!(left(&all)[15..], [(4, true), (0, true), (0, true)]);
        // One more, and nobody knows any more which ones that were.
        all[16] = 1;
        assert_eq!(left(&all)[15..], [(0, false), (0, false), (0, true)]);
    }

    #[test]
    fn nothing_from_elsewhere_controls_the_terminal() {
        let mut snapshot = full();
        snapshot.make_harmless();
        let mut about = About {
            name: "\x07".into(),
            what: "\u{202e}".into(),
            nodes: [(
                "\r".into(),
                AboutNode {
                    address: "\x1b".into(),
                    notes: vec!["\n".into()],
                },
            )]
            .into(),
            ..Default::default()
        };
        about.make_harmless();
        let shown = format!("{snapshot:?} {about:?}");
        // Debug output escapes such characters, and then has one backslash less.
        for raw in [
            "\"a\\u{1b}[2J\"",
            "\"\\u{7}\"",
            "\"\\r\"",
            "\"\\n\"",
            "\"\\u{1b}\"",
        ] {
            assert!(!shown.contains(raw), "{raw} in {shown}");
        }
        assert_eq!(shown.matches("a\\\\u{1b}[2J").count(), 9, "{shown}");
    }
}
