//! Runs one test on several agents.
//!
//! Works like the local `Coordinator`: once per control interval it merges what
//! the agents measured, asks the rate controller for a rate and splits that
//! between the agents. `docs/architecture.md` describes the protocol.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::future::{join, join_all, LocalBoxFuture};
use futures::stream::{FuturesUnordered, StreamExt};
use netanvil_core::clock::Clock;
use netanvil_core::control_loop::{log_signals, override_signals, ControlLoop, Holds};
use netanvil_core::Limits;
use netanvil_core::TraceFile;
use netanvil_metrics::histogram::quantile_ns;
use netanvil_metrics::{LatencyBuckets, LatencyHistograms};
use netanvil_proto::cluster::{
    heartbeats_per_interval, lease_for, Counts, LastUse, NodeResult, PrepareAnswer, PrepareRequest,
    RateRequest, RefusalCode, ReportRequest, StartRequest, StopRequest, Tally, TestPhase, TestRef,
    TestReport, TestRequest, WindowReport, PROTOCOL_VERSION, RELEASE,
};
use netanvil_proto::live::{AgentWindow, LiveAgent, NodePart, Window};
use netanvil_proto::possible::{LeftOut, Possible, MAX_WARNINGS, MAX_WARNING_BYTES, WARNINGS};
use netanvil_proto::result::{AgentSection, Figures, SaturationSection, Totals};
use netanvil_proto::watch::State;
use netanvil_proto::{LiveView, ResultDocument, LEADER_START_TIMEOUT};
use netanvil_serve::Name;
use netanvil_types::text::printable;
use netanvil_types::{
    ControllerView, Criterion, FailureKind, HoldCommand, Measured, MetricsSummary, NetAnvilError,
    NodeId, NodeState, Placement, RateConfig, RateController, Result, SaturationInfo, SignalName,
    SignalStore, TestConfig, Verdict, REQUEST_FAILED,
};

use tokio::time::Instant;

use crate::agents::{
    look_at, share_lists, update, within, AgentStatus, Memory, NoMemory, LOOK_AGAIN,
    REQUEST_TIMEOUT,
};
use crate::allocation::{allocate, divide, Capacity};
use crate::client::{brief, AgentCertificate, NodeClient, NodeError};
use crate::live::{Live, Seen};
use crate::node_window::{NodeWindow, NodeWindows};
use crate::pace::Pace;
use crate::result_store::CANCELLED;

/// Length of the agents' measurement windows.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// How long the leader waits for answers while the test runs. Long enough for
/// agents on a slow link, whatever the control interval. The load of an agent
/// that does not answer is redistributed later by this much at most, per round.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);
/// How long agents may take to finish an earlier test of this leader.
const EARLIER_TEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Time between two looks at an agent that is getting ready or finishing.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long the other agents may take to say that they cannot run a test either.
const MORE_FAILURES: Duration = Duration::from_secs(1);
/// How long agents may take to confirm that they end a test at once.
pub const STOP_NOW_TIMEOUT: Duration = Duration::from_secs(4);
/// How much later than the leader an agent may consider its time to be up.
const STRAGGLER_GRACE: Duration = Duration::from_secs(2);
/// Added to the time that an agent needs to finish.
pub const FINISH_MARGIN: Duration = Duration::from_secs(5);

/// What a call of a signal source waits for.
pub type SignalFuture = Pin<Box<dyn Future<Output = Vec<(String, f64)>> + Send>>;

/// Async signal source: called each tick to get external signals.
pub type AsyncSignalSource = Box<dyn FnMut() -> SignalFuture + Send>;

/// Creates the rate controller when load generation starts.
type ControllerFactory = Box<dyn FnOnce(std::time::Instant) -> Result<Box<dyn RateController>>>;

/// Something to do for a test while it runs. Carried out promptly, whatever the
/// coordinator is waiting for.
#[derive(Debug)]
pub enum LeaderCommand {
    /// End the test and keep the result so far. Has no effect if the load has
    /// ended by itself: nothing would be missing in the result.
    Cancel,
    /// Same, but do not wait for requests in flight, whoever ended the load.
    CancelNow,
    Hold(HoldCommand),
    Signal {
        name: SignalName,
        value: f64,
        /// When it has arrived. This can wait for a while.
        at: std::time::Instant,
    },
    UpdateController {
        action: String,
        params: serde_json::Value,
        reply: flume::Sender<std::result::Result<serde_json::Value, String>>,
    },
    DescribeController {
        reply: flume::Sender<std::result::Result<ControllerView, String>>,
    },
}

/// Result of a distributed test.
#[derive(Debug, Clone)]
pub struct DistributedTestResult {
    /// How long load was generated.
    pub duration: Duration,
    /// The sum of all nodes.
    pub tally: Tally,
    pub nodes: Vec<NodeOutcome>,
    pub cancelled: bool,
    /// Why this is not the result of the test that was asked for: names each
    /// agent that did not run it to the end.
    pub error: Option<String>,
    /// What went wrong with the control of the rate, and whether somebody held it.
    pub rate_warnings: Vec<String>,
}

impl DistributedTestResult {
    /// The result as programs read it, judged by these criteria.
    pub fn document(&self, criteria: &[Criterion]) -> ResultDocument {
        let Tally {
            counts, histograms, ..
        } = &self.tally;
        let verdict = Verdict::new(
            criteria,
            &Measured {
                duration: self.duration,
                counts: *counts,
                abandoned_requests: self.tally.abandoned_requests.unwrap_or(0),
                backpressure_drops: self.tally.backpressure_drops,
                response_time: &|q| quantile_ns(&histograms.response_time, q),
                service_time: &|q| quantile_ns(&histograms.service_time, q),
                is_complete: self.error.is_none() && !self.cancelled,
                rate_warnings: &self.rate_warnings,
            },
        );
        let was_cancelled = self.cancelled.then(|| CANCELLED.to_string());
        let agents = self.nodes.iter().map(NodeOutcome::section).collect();
        ResultDocument {
            error: self.error.clone().or(was_cancelled),
            verdict: Some(verdict),
            ..ResultDocument::of_agents(self.duration.as_secs_f64(), &self.tally, agents)
        }
    }
}

/// What became of a test on one agent.
#[derive(Debug, Clone)]
pub struct NodeOutcome {
    /// What the agent calls itself.
    pub id: NodeId,
    pub addr: String,
    /// The name in the certificate that it has shown there.
    pub certificate: Option<Name>,
    pub status: NodeStatus,
    pub error: Option<String>,
    /// Limits of its machine that may have influenced the test, and whether somebody else
    /// has used it in the name of this leader before.
    pub warnings: Vec<String>,
    pub target_rps: f64,
    /// From the agent's last report if it could not deliver its result.
    pub result: NodeResult,
}

impl NodeOutcome {
    fn section(&self) -> AgentSection {
        AgentSection {
            id: self.id.0.clone(),
            addr: Some(self.addr.clone()),
            certificate: self.certificate.as_ref().map(|name| name.to_string()),
            status: match self.status {
                NodeStatus::Completed => "completed",
                NodeStatus::Failed => "failed",
                NodeStatus::Lost => "lost",
            }
            .into(),
            error: self.error.clone(),
            target_rps: self.target_rps,
            workers: (!self.result.is_partial).then_some(self.result.workers as u64),
            figures: Figures::of_node(&self.result, self.warnings.clone()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStatus {
    /// The agent ran the test for as long as the leader wanted.
    Completed,
    Failed,
    /// The agent stopped answering.
    Lost,
}

/// An agent in this test.
struct Node {
    id: NodeId,
    addr: String,
    certificate: Option<AgentCertificate>,
    cores: usize,
    workers: usize,
    /// Its place among the agents, known when all are ready.
    placement: Placement,
    /// `None` until the agent was asked to prepare the test.
    phase: Option<TestPhase>,
    /// Whether the agent has confirmed that it got the test.
    accepted: bool,
    used: Used,
    /// Without a report for longer than its lease. By then it has stopped
    /// sending. Or it could not be told to end the test at once.
    lost: bool,
    error: Option<String>,
    /// The error is one of the configuration.
    invalid: bool,
    /// See [`NodeOutcome::warnings`]. Logged already.
    warnings: Vec<String>,
    /// See [`Possible`].
    left_out: LeftOut,
    /// The kinds of errors that the log has a message of.
    logged_errors: Vec<FailureKind>,
    /// When the latest report arrived. No earlier than the moment from which
    /// the agent's lease can run.
    reported: Instant,
    /// `TestReport::at_ms` of that report.
    reported_at_ms: u64,
    last_seen: SystemTime,
    report: Option<Arc<WindowReport>>,
    result: Option<NodeResult>,
    stop_confirmed: bool,
    stop_now_confirmed: bool,
    /// The rate that it was told, and what it can do.
    pace: Pace,
    /// Requests that it may send in total, if they are limited.
    allowed: u64,
}

/// Whether an agent has counted the test as a use by this leader.
enum Used {
    No,
    /// It was asked, and has not answered.
    Perhaps,
    /// With this ID.
    As(String),
}

/// Who an agent is.
#[derive(Clone, Copy)]
struct Identity<'a> {
    /// What it calls itself. That proves nothing.
    id: &'a NodeId,
    addr: &'a str,
    /// That of its certificate.
    name: Option<&'a Name>,
}

impl Identity<'_> {
    /// Whether it calls itself like another agent, by the address of that one or by
    /// the name in its certificate. Its results would look like those of the other.
    fn poses_as(self, other: Identity) -> bool {
        let NodeId(id) = self.id;
        // By default, this is HOST:PORT.
        let host = id.rsplit_once(':').map_or(id.as_str(), |(host, _)| host);
        let is_it = |name: &Name| [id, host].contains(&name.as_str());
        let by_name = other.name.is_some_and(is_it);
        id == other.addr || by_name && self.name != other.name
    }
}

fn name_in(certificate: &Option<AgentCertificate>) -> Option<&Name> {
    certificate.as_ref().and_then(|c| c.name.as_ref())
}

impl Node {
    fn identity(&self) -> Identity<'_> {
        Identity {
            id: &self.id,
            addr: &self.addr,
            name: name_in(&self.certificate),
        }
    }

    /// Whether the test may still occupy the agent.
    fn is_open(&self) -> bool {
        !self.lost && self.phase.is_some_and(|p| p != TestPhase::Finished)
    }

    fn is_running(&self) -> bool {
        !self.lost && self.phase == Some(TestPhase::Running)
    }

    /// Whether it may have sent requests, also if it is lost.
    fn has_run(&self) -> bool {
        let is_running = |p| matches!(p, TestPhase::Running | TestPhase::Draining);
        self.report.is_some() || self.phase.is_some_and(is_running)
    }

    /// `why` can be in the agent's own words.
    fn fail(&mut self, why: String) {
        if self.error.is_none() {
            let why = brief(&why);
            tracing::error!(node = %self.id, "{why}");
            self.error = Some(why);
        }
    }

    /// What it said was too much, or about something that is not there. The log has a line
    /// for the first time.
    fn leave_out(&mut self, more: LeftOut) {
        if self.left_out.is_empty() && !more.is_empty() {
            self.left_out = more;
            tracing::warn!("{} ({}): {}", self.id, self.addr, self.about_left_out());
        } else {
            self.left_out.extend(more);
        }
    }

    fn about_left_out(&self) -> String {
        let what: Vec<_> = self.left_out.iter().copied().collect();
        format!(
            "this agent has sent more than there can be in this test, and that was left out: {}. \
             No agent of this release does that, so do not trust its other numbers either, and \
             look at its machine",
            what.join("; ")
        )
    }

    /// See [`NodeOutcome::warnings`].
    fn all_warnings(&self) -> Vec<String> {
        let mut all = self.warnings.clone();
        if !self.left_out.is_empty() {
            all.push(self.about_left_out());
        }
        all
    }

    /// Say why its requests fail, once for each kind of error.
    fn log_first_errors(&mut self, window: &WindowReport) {
        for error in window.first_errors.list() {
            let kind = error.outcome;
            if !self.logged_errors.contains(&kind) {
                self.logged_errors.push(kind);
                let kind = kind.name();
                tracing::warn!(node = %self.id, kind, "{REQUEST_FAILED}{}", error.message);
            }
        }
    }

    /// Requests that it has used of those it was allowed to send, as far as is
    /// known.
    fn used(&self) -> u64 {
        let in_flight = self.report.as_ref().map_or(0, |r| r.in_flight);
        self.counts().requests + in_flight
    }

    fn counts(&self) -> Counts {
        match (&self.result, &self.report) {
            (Some(result), _) => result.tally.counts,
            (None, Some(report)) => report.measured,
            (None, None) => Counts::default(),
        }
    }
}

/// Why load generation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The agents end by themselves, too.
    TimeUp,
    /// A limit of the test was reached. The agents have to be stopped, but as if
    /// they had noticed that themselves.
    Limit,
    /// The agents have to be stopped.
    Stop,
}

type Answers<T> = Vec<(usize, std::result::Result<T, NodeError>)>;

type ProgressCallback = Box<dyn FnMut(&LiveView)>;

/// Orchestrates one load test across multiple agents.
pub struct DistributedCoordinator<C> {
    client: Rc<C>,
    addrs: Vec<String>,
    config: TestConfig,
    test: TestRef,
    lease: Duration,
    possible: Possible,
    nodes: Vec<Node>,
    /// What is known about each of them. In the same order while the test runs.
    agents: Arc<Mutex<Vec<AgentStatus>>>,
    memory: Rc<dyn Memory>,
    /// When all of them were asked for more than a test needs.
    looked: Instant,
    /// Sequence number of the last rate that was sent.
    seq: u64,
    new_controller: Option<ControllerFactory>,
    /// Decides on the total rate. Has a controller from the start of load
    /// generation.
    control: ControlLoop,
    holds: Holds,
    /// When the load began.
    began: Option<Instant>,
    /// Whether agents may send.
    generating: bool,
    limits: Limits,
    /// Load generation has begun, but not on every agent.
    incomplete_start: bool,
    /// How much later than expected agents may stop by themselves.
    straggler_grace: Duration,
    windows: NodeWindows,
    latest_window: Option<Window>,
    signal_source: Option<AsyncSignalSource>,
    pushed_signals: SignalStore,
    commands: (flume::Sender<LeaderCommand>, flume::Receiver<LeaderCommand>),
    cancelled: bool,
    /// Do not wait for requests in flight.
    stop_now: bool,
    /// IDs of earlier tests of this leader for which nobody wants to wait.
    unwanted: Vec<String>,
    /// There was nothing left to cancel when the load ended: all of it has been
    /// generated, or as much as a limit allows, or the test has failed.
    is_decided: bool,
    /// The load came to its end, and nobody cut it off.
    load_ended: bool,
    on_progress: Option<ProgressCallback>,
    on_load_ended: Option<Box<dyn FnOnce()>>,
    /// For those who watch the test, if anybody can.
    live: Option<Live>,
}

impl<C: NodeClient + 'static> DistributedCoordinator<C> {
    /// A test on the agents at `addrs`, which have to be `HOST:PORT`.
    pub fn new(client: C, addrs: Vec<String>, config: TestConfig, test: TestRef) -> Self {
        let rate = config.rate.clone();
        let trace = config.control_trace.clone();
        let timing = control_timing(&config);
        let new_controller = move |start| {
            let clock = Arc::new(RuntimeClock);
            let trace_file = TraceFile::open(&rate, trace.as_deref());
            let controller = netanvil_core::build_rate_controller(
                &rate,
                &timing,
                start,
                clock,
                trace.as_deref(),
            )?;
            // Built when the agents are ready: the test starts now.
            trace_file.start();
            Ok(controller)
        };
        let http = config.protocol.http();
        let response_signals = http.map(|http| http.response_signal_headers.clone());
        Self {
            client: Rc::new(client),
            addrs,
            test,
            lease: lease_for(config.control_interval),
            possible: Possible::of(&config),
            nodes: Vec::new(),
            agents: Arc::default(),
            memory: Rc::new(NoMemory),
            looked: Instant::now(),
            seq: 0,
            new_controller: Some(Box::new(new_controller)),
            control: ControlLoop::default(),
            holds: Holds::default(),
            began: None,
            generating: false,
            limits: Limits::from_config(&config),
            incomplete_start: false,
            straggler_grace: STRAGGLER_GRACE,
            windows: NodeWindows::new(response_signals.unwrap_or_default()),
            latest_window: None,
            signal_source: None,
            pushed_signals: Default::default(),
            commands: flume::unbounded(),
            cancelled: false,
            stop_now: false,
            unwanted: Vec::new(),
            is_decided: false,
            load_ended: false,
            on_progress: None,
            on_load_ended: None,
            live: None,
            config,
        }
    }

    /// Use this rate controller instead of the configured one.
    pub fn set_rate_controller(&mut self, controller: Box<dyn RateController>) {
        self.new_controller = Some(Box::new(move |_| Ok(controller)));
    }

    /// Set an async signal source called each coordinator tick.
    pub fn set_signal_source<F, Fut>(&mut self, mut f: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Vec<(String, f64)>> + Send + 'static,
    {
        self.signal_source = Some(Box::new(move || Box::pin(f())));
    }

    pub fn on_progress(&mut self, f: impl FnMut(&LiveView) + 'static) {
        self.on_progress = Some(Box::new(f));
    }

    /// Call `f` when no more load is generated. After that, a command other than
    /// to cancel the test has no effect.
    pub fn on_load_ended(&mut self, f: impl FnOnce() + 'static) {
        self.on_load_ended = Some(Box::new(f));
    }

    /// Tell everything to whoever watches the test, which has begun there.
    pub(crate) fn set_live(&mut self, live: Live) {
        self.live = Some(live);
    }

    /// If agents are still busy with one of these earlier tests of this leader, do
    /// not wait for its requests in flight.
    pub fn set_unwanted(&mut self, test_ids: Vec<String>) {
        self.unwanted = test_ids;
    }

    /// Where to keep the state of the agents up to date.
    pub fn set_agents(&mut self, agents: Arc<Mutex<Vec<AgentStatus>>>) {
        self.agents = agents;
    }

    /// What this leader knows of its earlier tests. Without that, only another address
    /// can show that somebody else uses its name.
    pub fn set_memory(&mut self, memory: Rc<dyn Memory>) {
        self.memory = memory;
    }

    /// Controls the test while [`run`](Self::run) is running.
    pub fn commands(&self) -> flume::Sender<LeaderCommand> {
        self.commands.0.clone()
    }

    /// Run the test. An error means that no load was generated.
    ///
    /// Every agent has to take part. If one cannot be reached or rejects the
    /// test, the others are stopped and the error names each agent that failed
    /// and why: a test at a fraction of the intended capacity, or one spread
    /// over fewer nodes than asked for, would give misleading results.
    ///
    /// Returns when the agents are free again or cannot be reached.
    pub async fn run(&mut self) -> Result<DistributedTestResult> {
        if let Err(e) = self.connect().await {
            if !self.cancelled {
                return Err(e);
            }
            // Whoever has cancelled the test may not know that it could not run.
            let mut result = self.result(Duration::ZERO);
            result.error = Some(e.to_string());
            return Ok(result);
        }
        let started = match self.bring_up().await {
            Ok(started) => started,
            Err(e) => {
                self.wind_down(End::Stop).await;
                if self.cancelled {
                    return Ok(self.result(Duration::ZERO));
                }
                return Err(e);
            }
        };
        let all_started = self.start_agents().await;
        // The last one to start is also the last one to finish.
        self.straggler_grace = STRAGGLER_GRACE + started.elapsed();
        let end = match all_started {
            true => self.generate_load(started).await,
            false => End::Stop,
        };
        // Whoever reads this in the log can rely on it.
        self.note_end(&end);
        if all_started && !self.cancelled {
            tracing::info!("the load has ended, waiting for outstanding requests");
        }
        let elapsed = started.elapsed().min(self.config.duration);
        self.wind_down(end).await;
        self.fetch_results().await;
        self.generating = false;
        self.report_progress(elapsed);
        Ok(self.result(elapsed))
    }

    // --- Before the load -----------------------------------------------------

    /// Find out who the agents are.
    async fn connect(&mut self) -> Result<()> {
        if self.addrs.is_empty() {
            return Err(NetAnvilError::Other("no agents to run the test on".into()));
        }
        let longest = longest(&self.config);
        let lasts = self.client.leader_lasts(longest);
        if let Some(known) = lasts.map_err(|e| NetAnvilError::Other(format!("this leader: {e}")))? {
            tracing::warn!("this leader: {known}");
        }
        let (client, addrs) = (self.client.clone(), self.addrs.clone());
        let looks = self.while_obeying(look_at(&*client, &addrs)).await;
        self.looked = Instant::now();
        update(&self.agents, &*client, &addrs, &looks, &*self.memory);

        let mut problems = Vec::new();
        let mut instances: Vec<(String, String)> = Vec::new();
        let mut left_behind = Vec::new();
        for (addr, look) in addrs.iter().zip(looks) {
            let certificate = self.client.certificate(addr);
            let description = match look {
                Ok(look) => look.description,
                Err(e) => {
                    problems.push(format!("{addr}: {e}"));
                    continue;
                }
            };
            if let Err(problem) = description.check_version() {
                problems.push(format!("{addr}: {problem}"));
                continue;
            }
            let same_process = instances
                .iter()
                .find(|(i, _)| !i.is_empty() && *i == description.instance);
            let same_id = self.nodes.iter().find(|n| n.id == description.node.id);
            if let Some((_, other)) = same_process {
                problems.push(format!("{addr}: is the same agent as {other}"));
                continue;
            }
            if let Some(other) = same_id {
                problems.push(format!(
                    "{addr}: has the same node ID as {}, '{}'; use --node-id to change it",
                    other.addr, other.id
                ));
                continue;
            }
            let new = Identity {
                id: &description.node.id,
                addr,
                name: name_in(&certificate),
            };
            let confused = self.nodes.iter().map(Node::identity).find_map(|old| {
                let either_way = [(new, old), (old, new)];
                either_way.into_iter().find(|(a, b)| a.poses_as(*b))
            });
            if let Some((this, other)) = confused {
                problems.push(format!(
                    "{}: calls itself '{}', but that is the name of the agent at {}; use \
                     --node-id to change it",
                    this.addr, this.id, other.addr
                ));
                continue;
            }
            match self.client.agent_lasts(addr, longest) {
                Ok(None) => {}
                Ok(Some(known)) => tracing::warn!(id = %description.node.id, "{addr}: {known}"),
                Err(problem) => {
                    problems.push(format!("{addr}: {problem}"));
                    continue;
                }
            }
            instances.push((description.instance, addr.clone()));
            if let Some(test) = description.busy_with {
                if test.leader_id == self.test.leader_id {
                    left_behind.push((self.nodes.len(), test));
                }
            }
            let node = description.node;
            tracing::info!(id = %node.id, cores = node.cores, "found agent at {addr}");
            self.nodes.push(Node {
                id: node.id,
                addr: addr.clone(),
                certificate,
                cores: node.cores,
                workers: node.cores,
                placement: Placement::alone(node.cores),
                phase: None,
                accepted: false,
                used: Used::No,
                lost: false,
                error: None,
                invalid: false,
                warnings: Vec::new(),
                left_out: LeftOut::new(),
                logged_errors: Vec::new(),
                reported: Instant::now(),
                reported_at_ms: 0,
                last_seen: SystemTime::now(),
                report: None,
                result: None,
                stop_confirmed: false,
                stop_now_confirmed: false,
                pace: Pace::default(),
                allowed: 0,
            });
        }
        if problems.is_empty() {
            self.end_earlier_tests(left_behind).await;
            return Ok(());
        }
        Err(NetAnvilError::Other(format!(
            "{} of {} agents cannot take part in the test: {}",
            problems.len(),
            addrs.len(),
            problems.join("; ")
        )))
    }

    /// End what is left of this leader's own earlier tests. It runs one at a
    /// time, so an agent is only still busy with another if the leader was
    /// restarted or had lost the agent. Agents that do not get free in time
    /// will refuse the new test.
    async fn end_earlier_tests(&mut self, mut left: Vec<(usize, TestRef)>) {
        let deadline = Instant::now() + EARLIER_TEST_TIMEOUT;
        for (i, test) in &left {
            tracing::warn!(node = %self.nodes[*i].id, "still busy with {test}, stopping that");
        }
        while !left.is_empty() && !self.cancelled && Instant::now() < deadline {
            let stops = left.iter().map(|(i, test)| {
                let (client, addr) = (self.client.clone(), self.nodes[*i].addr.clone());
                let request = StopRequest {
                    test: test.clone(),
                    now: self.unwanted.contains(&test.test_id),
                    load_ended: false,
                };
                async move {
                    // Whether that helped shows in the description.
                    let _ = within(REQUEST_TIMEOUT, client.stop(&addr, &request)).await;
                    within(REQUEST_TIMEOUT, client.describe(&addr)).await
                }
            });
            let stops: Vec<_> = stops.collect();
            let mut answers = self.while_obeying(join_all(stops)).await.into_iter();
            left.retain(|(_, test)| match answers.next() {
                Some(Ok(description)) => description.busy_with.as_ref() == Some(test),
                _ => true,
            });
            if !left.is_empty() {
                self.pause(POLL_INTERVAL).await;
            }
        }
    }

    /// Get every agent ready to generate load. Returns when the test begins. On
    /// an error, agents may be left with the test in any phase.
    async fn bring_up(&mut self) -> Result<Instant> {
        let deadline = Instant::now() + LEADER_START_TIMEOUT;
        self.prepare().await?;
        self.await_ready(deadline).await?;

        // The time that it takes to load a plugin is not part of the test.
        let started = Instant::now();
        let new_controller = self.new_controller.take();
        let controller = new_controller
            .ok_or_else(|| NetAnvilError::Other("a coordinator runs only one test".into()))?(
            started.into_std(),
        )?;
        self.control.start(controller);
        self.began = Some(started);
        self.generating = true;
        let (mut first_worker, total_workers) = (0, self.nodes.iter().map(|n| n.workers).sum());
        for node in &mut self.nodes {
            node.placement = Placement {
                first_worker,
                total_workers,
            };
            first_worker += node.workers;
        }
        let all: Vec<_> = (0..self.nodes.len()).collect();
        self.share_out(&all);
        self.allow_requests(&all);
        if let Some(live) = &self.live {
            live.load_begins(started);
        }
        self.tell_control();
        Ok(started)
    }

    /// Tell every agent to start. Returns false if one has not.
    ///
    /// Without an answer, an agent may have started or not. It is asked, and
    /// told again if it has not.
    async fn start_agents(&mut self) -> bool {
        let deadline = Instant::now() + self.lease;
        let mut waiting: Vec<usize> = (0..self.nodes.len()).collect();
        loop {
            let seq = self.next_seq();
            let requests = self.requests(self.patience(), &waiting, |client, node| {
                let addr = node.addr.clone();
                let request = StartRequest {
                    rate: self.rate_request(node, seq),
                    placement: node.placement,
                };
                Box::pin(async move { client.start(&addr, &request).await })
            });
            let answers = self.while_obeying(requests).await;
            let mut reasons = Vec::new();
            for (i, answer) in answers {
                let node = &mut self.nodes[i];
                match answer {
                    Ok(()) => node.phase = node.phase.max(Some(TestPhase::Running)),
                    // An earlier attempt may have reached it.
                    Err(
                        e @ (NodeError::NoAnswer(_)
                        | NodeError::Refused {
                            code: RefusalCode::WrongPhase | RefusalCode::OutOfOrder,
                            ..
                        }),
                    ) => {
                        tracing::warn!(node = %node.id, "start not confirmed: {e}");
                        reasons.push((i, e));
                    }
                    Err(e) => node.fail(e.to_string()),
                }
            }
            if !reasons.is_empty() {
                self.ask_for_reports(self.patience(), Node::is_open).await;
            }
            reasons.retain(|(i, _)| {
                let node = &self.nodes[*i];
                node.is_open() && node.phase < Some(TestPhase::Running)
            });
            let give_up = self.cancelled || Instant::now() >= deadline;
            if reasons.is_empty() || give_up {
                if !self.cancelled {
                    for (i, e) in reasons {
                        self.nodes[i].fail(format!("did not confirm the start: {e}"));
                    }
                }
                break;
            }
            waiting = reasons.into_iter().map(|(i, _)| i).collect();
        }
        self.publish_agents();
        self.incomplete_start = self.nodes.iter().any(|n| n.error.is_some());
        !self.incomplete_start
    }

    /// The test for each agent. Those with the same number of workers share one,
    /// because the configuration can contain a large plugin.
    fn prepare_requests(&self) -> Vec<Rc<PrepareRequest>> {
        let workers = self.nodes.iter().map(|node| match self.config.cores {
            0 => node.cores.max(1),
            configured => configured,
        });
        let workers: Vec<usize> = workers.collect();
        let all: usize = workers.iter().sum();
        // The rate is shared out by workers, until some of them cannot keep up.
        let load = self.config.planned_load();
        let mut requests = HashMap::new();
        let request = |&workers: &usize| {
            let request = requests.entry(workers).or_insert_with(|| {
                Rc::new(PrepareRequest {
                    protocol_version: PROTOCOL_VERSION,
                    release: RELEASE.into(),
                    test: self.test.clone(),
                    lease_ms: self.lease.as_millis() as u64,
                    config: self.config_for_agents(),
                    planned_load: load.share(workers as f64 / all as f64),
                })
            });
            request.clone()
        };
        workers.iter().map(request).collect()
    }

    /// Give the test to all agents, and wait until each has said whether it takes it.
    async fn prepare(&mut self) -> Result<()> {
        let addrs: Vec<String> = self.nodes.iter().map(|node| node.addr.clone()).collect();
        let uses_before = self.memory.forget(&addrs);
        self.offer_test().await;
        let uses = self.nodes.iter().zip(uses_before);
        let uses = uses.filter_map(|(node, before)| {
            let last = match &node.used {
                Used::No => before,
                Used::Perhaps => None,
                Used::As(id) => Some(id.clone()),
            };
            Some((node.addr.clone(), last?))
        });
        self.memory.remember(uses.collect());
        self.check_everyone_takes_part()
    }

    async fn offer_test(&mut self) {
        let requests = self.prepare_requests();
        // The configuration can contain a large plugin.
        let limit = LEADER_START_TIMEOUT / 2;
        let client = self.client.clone();
        let ask = |node: &mut Node, i: usize| {
            let request = requests[i].clone();
            let (client, addr) = (client.clone(), node.addr.clone());
            // Until it has refused, an agent may have got the request, and has
            // to be stopped if the test does not start.
            node.phase = Some(TestPhase::Preparing);
            node.used = Used::Perhaps;
            async move {
                let asked = SystemTime::now();
                let answer = within(limit, client.prepare(&addr, &request)).await;
                let checked = answer.and_then(|answer| match answer.check() {
                    Ok(()) => Ok((answer, asked)),
                    Err(problem) => Err(NodeError::NoAnswer(problem)),
                });
                (i, checked)
            }
        };
        // Leaders that want the same agents ask the same one first. Whoever gets
        // it gets the others as well, instead of each getting some of them.
        let first = (0..self.nodes.len()).min_by_key(|&i| &self.nodes[i].id.0);
        let mut answers = FuturesUnordered::new();
        if let Some(first) = first {
            answers.push(ask(&mut self.nodes[first], first));
        }
        // Agents that were fast have a lease already.
        let mut reports: Option<LocalBoxFuture<'static, Answers<TestReport>>> = None;
        let mut ticker = tokio::time::interval(self.patience());
        let mut deadline = None;
        let commands = self.commands.1.clone();
        while !self.cancelled {
            tokio::select! {
                biased;
                Ok(command) = commands.recv_async() => self.obey(command),
                answer = answers.next() => {
                    let Some((i, answer)) = answer else { break };
                    let busy = matches!(
                        &answer,
                        Err(NodeError::Refused { code: RefusalCode::Busy, .. })
                    );
                    if Some(i) == first && !busy {
                        let nodes = self.nodes.iter_mut().enumerate();
                        answers.extend(nodes.filter(|(j, _)| *j != i).map(|(j, n)| ask(n, j)));
                    }
                    let node = &mut self.nodes[i];
                    match answer {
                        Ok((answer, asked)) => {
                            node.accepted = true;
                            node.reported = Instant::now();
                            self.note_use(i, answer, asked);
                        }
                        Err(e) => {
                            if let NodeError::Refused { code, .. } = &e {
                                node.phase = None;
                                node.invalid |= *code == RefusalCode::Invalid;
                                // All others are said before anything is begun.
                                if *code != RefusalCode::Other {
                                    node.used = Used::No;
                                }
                            }
                            node.fail(e.to_string());
                        }
                    }
                }
                answers = async { reports.as_mut().expect("checked").await }, if reports.is_some() => {
                    reports = None;
                    self.take_reports(answers);
                }
                _ = ticker.tick(), if reports.is_none() => {
                    let accepted = self.which(|n| n.accepted && n.is_open());
                    reports = Some(self.report_requests(self.patience(), &accepted));
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)),
                    if deadline.is_some() => break,
            }
            if deadline.is_none() && self.nodes.iter().any(|n| n.error.is_some()) {
                deadline = Some(Instant::now() + MORE_FAILURES);
            }
        }
    }

    /// Now it is certain who has used an agent before this test. If that seems to have
    /// been somebody else in the name of this leader, the result says so.
    fn note_use(&mut self, i: usize, answer: PrepareAnswer, asked: SystemTime) {
        let (own_name, node) = (self.client.name(), &mut self.nodes[i]);
        node.used = Used::As(answer.use_id);
        let agent = &mut self.agents.lock().unwrap()[i];
        // This leader has not used it since it was asked who it is. So one that was not
        // known then is not its own, unless it has no idea what its machine does.
        let is_own = |said: &LastUse, at| {
            let is_known = self.memory.is_own(&node.addr, said, at).is_some();
            is_known.then_some(false)
        };
        agent.add_uses(answer.last_use.as_slice(), asked, own_name.as_str(), is_own);
        node.warnings.extend(agent.about_use().cloned());
    }

    /// The configuration without what the leader takes care of for all agents
    /// together: the rate, limits that apply to the whole test and signals from
    /// outside.
    fn config_for_agents(&self) -> TestConfig {
        // Without `..`, so that a new field needs a decision.
        let TestConfig {
            targets,
            duration,
            scheduler,
            cores,
            timeout,
            max_in_flight,
            warmup,
            drain_timeout,
            spin,
            plugin,
            protocol,
            event_log,
            rate: _,
            control_interval: _,
            max_requests: _,
            max_errors: _,
            max_refused: _,
            max_bytes: _,
            external_metrics: _,
            control_trace: _,
            criteria: _,
        } = self.config.clone();
        TestConfig {
            targets,
            duration,
            scheduler,
            cores,
            timeout,
            max_in_flight,
            warmup,
            drain_timeout,
            spin,
            plugin,
            protocol,
            event_log,
            // The rate comes with the start.
            rate: RateConfig::Static { rps: 0.0 },
            control_interval: REPORT_INTERVAL,
            max_requests: None,
            max_errors: None,
            max_refused: None,
            max_bytes: None,
            external_metrics: None,
            control_trace: None,
            criteria: Vec::new(),
        }
    }

    async fn await_ready(&mut self, deadline: Instant) -> Result<()> {
        let mut deadline = deadline;
        let mut failed = false;
        loop {
            if self.cancelled {
                return Err(NetAnvilError::Other("the test was cancelled".into()));
            }
            let waiting: Vec<usize> = (0..self.nodes.len())
                .filter(|&i| self.nodes[i].is_open())
                .filter(|&i| self.nodes[i].phase < Some(TestPhase::Ready))
                .collect();
            if !failed && self.nodes.iter().any(|n| n.error.is_some()) {
                failed = true;
                deadline = deadline.min(Instant::now() + MORE_FAILURES);
            }
            if waiting.is_empty() {
                return self.check_everyone_takes_part();
            }
            if Instant::now() >= deadline {
                if !failed {
                    for i in waiting {
                        self.nodes[i].fail("did not get ready in time".into());
                    }
                }
                return self.check_everyone_takes_part();
            }
            self.pause(POLL_INTERVAL).await;
            // Those that are ready, too: it renews their leases.
            self.ask_for_reports(self.patience(), Node::is_open).await;
            for node in &mut self.nodes {
                if node.phase == Some(TestPhase::Finished) {
                    node.fail("ended the test before it started".into());
                }
            }
        }
    }

    fn check_everyone_takes_part(&self) -> Result<()> {
        match self.failures() {
            None => Ok(()),
            Some(failures) => {
                let why = format!("{failures} (the test was not started)");
                // If an agent has another problem as well, the test may be fine.
                let mut failed = self.nodes.iter().filter(|n| n.error.is_some());
                Err(match failed.all(|n| n.invalid) {
                    true => NetAnvilError::Config(why),
                    false => NetAnvilError::Other(why),
                })
            }
        }
    }

    // --- Load ----------------------------------------------------------------

    async fn generate_load(&mut self, started: Instant) -> End {
        let heartbeats = heartbeats_per_interval(self.config.control_interval);
        let length = self.heartbeat();
        let mut count = 0;
        let end = started + self.config.duration;
        let mut ticker = tokio::time::interval_at(started + length, length);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let commands = self.commands.1.clone();
        loop {
            if self.cancelled {
                tracing::info!("test cancelled");
                return End::Stop;
            }
            let change = self.control.until_next_change();
            tokio::select! {
                biased;
                Ok(command) = commands.recv_async() => self.obey(command),
                _ = tokio::time::sleep_until(end) => return End::TimeUp,
                // Before the changes of the rate. If those are close together, the next
                // is due before all agents have answered to the last, and nobody would
                // look after the agents. A tick makes the changes that are due as well.
                _ = ticker.tick() => {
                    count += 1;
                    self.tick(count % heartbeats == 0).await;
                    self.report_progress(started.elapsed());
                    if !self.nodes.iter().any(Node::is_running) {
                        tracing::warn!("no agent is generating load any more");
                        return End::Stop;
                    }
                    if self.limits.reached(&self.counts()) {
                        return End::Limit;
                    }
                    if self.looked.elapsed() >= LOOK_AGAIN {
                        self.share_lists().await;
                    }
                }
                _ = tokio::time::sleep(change.unwrap_or_default()), if change.is_some() => {
                    let previous = self.control.rate();
                    self.control.update(None);
                    self.send_rates(previous).await;
                }
            }
        }
    }

    /// Somebody can have revoked a certificate since the test has begun, and a test can
    /// take days.
    async fn share_lists(&mut self) {
        self.looked = Instant::now();
        let client = self.client.clone();
        let requests = self.which(Node::is_running).into_iter().map(|i| {
            let agent = &self.agents.lock().unwrap()[i];
            let (addr, mut lists) = (agent.addr.clone(), agent.revocation_lists.clone());
            let (client, test) = (client.clone(), Some(self.test.clone()));
            async move {
                let about = share_lists(&*client, &addr, &mut lists, test, ANSWER_TIMEOUT).await;
                (i, lists, about)
            }
        });
        let requests = join_all(requests.collect::<Vec<_>>());
        for (i, lists, about) in self.while_obeying(requests).await {
            self.agents.lock().unwrap()[i].set_lists(lists, about);
        }
    }

    /// See how the agents are doing and what each has to do until the next
    /// tick. The total rate only changes if `control` says so.
    async fn tick(&mut self, control: bool) {
        let source = self.signal_source.as_mut().filter(|_| control);
        let polled = source.map(|source| source());
        let polled = async move {
            match polled {
                Some(signals) => tokio::time::timeout(ANSWER_TIMEOUT, signals)
                    .await
                    .unwrap_or_else(|_| {
                        tracing::warn!("the source of external signals is too slow");
                        Vec::new()
                    }),
                None => Vec::new(),
            }
        };
        let running = self.which(Node::is_running);
        let reports = self.report_requests(ANSWER_TIMEOUT, &running);
        let (answers, polled) = self.while_obeying(join(reports, polled)).await;
        self.take_reports(answers);

        for node in self.nodes.iter().filter(|n| !n.is_running()) {
            self.windows.remove(&node.id);
        }
        let running: Vec<&Node> = self.nodes.iter().filter(|n| n.is_running()).collect();
        let reports = running
            .iter()
            .filter_map(|n| Some((&n.id, n.report.as_deref()?)));
        let summary = control.then(|| self.windows.advance(reports)).flatten();

        let previous = self.control.rate();
        if let Some(mut summary) = summary {
            let pushed = self.pushed_signals.current(Instant::now().into_std());
            override_signals(
                &mut summary.external_signals,
                polled.into_iter().chain(pushed),
            );
            log_signals(&summary.external_signals);
            self.judge_paces();
            self.control.update(Some(&summary));
            self.latest_window = Some(self.window(&summary));
        } else {
            self.control.update(None);
        }
        self.send_rates(previous).await;
    }

    /// Tell every agent its share of the rate, which was `previous` until now.
    async fn send_rates(&mut self, previous: f64) {
        let rps = self.control.rate();
        if (rps - previous).abs() > 0.01 {
            let window = self.latest_window.as_ref();
            tracing::info!(
                previous_rps = previous,
                new_rps = rps,
                error_ratio = window.and_then(|w| w.error_ratio),
                latency_p99_ms = window.and_then(|w| w.latency_p99_ms),
                "leader rate adjustment"
            );
        }

        // Every time, since an agent may have missed the last one.
        let running = self.which(Node::is_running);
        self.share_out(&running);
        self.allow_requests(&running);
        let seq = self.next_seq();
        let requests = self.requests(ANSWER_TIMEOUT, &running, |client, node| {
            let (addr, request) = (node.addr.clone(), self.rate_request(node, seq));
            Box::pin(async move { client.set_rate(&addr, &request).await })
        });
        let answers = self.while_obeying(requests).await;
        for (i, answer) in answers {
            if let Err(e) = answer {
                // The next report will tell if this is a problem.
                tracing::warn!(node = %self.nodes[i].id, "rate not changed: {e}");
            }
        }
        self.tell_control();
    }

    /// Learn what saturated agents are capable of.
    fn judge_paces(&mut self) {
        for node in self.nodes.iter_mut().filter(|n| n.is_running()) {
            let (Some(report), Some(window)) = (&node.report, self.windows.of(&node.id)) else {
                continue;
            };
            let is_saturated = is_overloaded(&report.saturation);
            let NodeWindow {
                seq, secs, started, ..
            } = *window;
            node.pace.judge(seq, started, secs, is_saturated);
        }
    }

    /// Decide what each of the agents in `among` gets of the total rate.
    fn share_out(&mut self, among: &[usize]) {
        let mut capacities = Vec::with_capacity(among.len());
        for &i in among {
            let node = &self.nodes[i];
            capacities.push(Capacity {
                workers: node.workers,
                limit: node.pace.limit(),
            });
        }
        for (&i, rps) in among.iter().zip(allocate(self.control.rate(), &capacities)) {
            self.nodes[i].pace.tell(rps);
        }
        if let Some(live) = &self.live {
            let mut shares = vec![0.0; self.nodes.len()];
            among
                .iter()
                .for_each(|&i| shares[i] = self.nodes[i].pace.rps());
            live.share_out(self.nodes.iter().map(|node| &node.id).zip(shares));
        }
    }

    /// Decide how many requests each of the agents in `among` may send, so that
    /// all together never send more than the test allows. Each gets enough for
    /// the time until it is told again. An agent that was given more than that
    /// could be slower than expected, and then others would lack them.
    fn allow_requests(&mut self, among: &[usize]) {
        let Some(limit) = self.limits.requests else {
            return;
        };
        // One that does not send any more has no use for the rest.
        let given = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| match among.contains(&i) {
                true => node.allowed,
                false => node.counts().requests,
            });
        let available = limit.saturating_sub(given.sum());
        // What is known about an agent is up to one report and one tick old, and
        // it takes as long until the next request arrives. A tick has two rounds
        // of requests, which can take longer than a short interval.
        let tick = self.heartbeat().max(2 * ANSWER_TIMEOUT);
        let ahead = 2 * (REPORT_INTERVAL + tick) + REPORT_INTERVAL;
        let mut wanted = Vec::with_capacity(among.len());
        for &i in among {
            let node = &self.nodes[i];
            let needed = node.used() + (node.pace.rps() * ahead.as_secs_f64()).ceil() as u64;
            wanted.push(needed.saturating_sub(node.allowed));
        }
        for (&i, more) in among.iter().zip(divide(available, &wanted)) {
            self.nodes[i].allowed += more;
        }
    }

    /// Time between two ticks. Agents are not left alone for a whole control
    /// interval if it is long.
    fn heartbeat(&self) -> Duration {
        self.config.control_interval / heartbeats_per_interval(self.config.control_interval)
    }

    // --- After the load ------------------------------------------------------

    /// From now on, a signal does not change how the test has ended.
    fn note_end(&mut self, end: &End) {
        self.is_decided = !self.cancelled;
        self.load_ended = self.is_decided && !matches!(end, End::Stop);
        if let Some(callback) = self.on_load_ended.take() {
            callback();
        }
        if let Some(live) = &self.live {
            live.load_ends();
        }
    }

    /// Wait until no agent is occupied by the test any more.
    async fn wind_down(&mut self, end: End) {
        self.note_end(&end);
        let now = Instant::now();
        let mut stop_at = match end {
            End::Stop | End::Limit => now,
            End::TimeUp => now + self.straggler_grace,
        };
        let deadline = stop_at + time_to_finish(&self.config);
        let mut confirm_by = None;
        while self.nodes.iter().any(Node::is_open) {
            let now = Instant::now();
            let mut unreachable = Vec::new();
            if now >= deadline {
                for node in self.nodes.iter_mut().filter(|n| n.is_open()) {
                    node.fail("did not finish the test in time".into());
                }
                break;
            }
            if self.cancelled {
                stop_at = stop_at.min(now);
            }
            if self.stop_now {
                let confirm_by = *confirm_by.get_or_insert(now + STOP_NOW_TIMEOUT);
                unreachable = self.stop_at_once(confirm_by).await;
            } else if now >= stop_at {
                // One that is draining has stopped by itself.
                let unstopped = self.which(|n| {
                    n.is_open() && n.phase < Some(TestPhase::Draining) && !n.stop_confirmed
                });
                self.stop(&unstopped, false, self.patience()).await;
            }
            // They would only take the time in which they can be told to stop.
            let whom = |n: &Node| n.is_open() && !unreachable.contains(&n.id);
            self.ask_for_reports(self.patience(), whom).await;
            self.publish_agents();
            if self.nodes.iter().any(Node::is_open) {
                self.pause(POLL_INTERVAL).await;
            }
        }
    }

    /// Tell the agents that have not confirmed it yet to end the test at once.
    /// One that still has not at the end of `confirm_by` counts as lost. Until
    /// then, a broken connection or a pause is no reason to do without its
    /// result, nor to let it wait for its requests. Returns those that did not
    /// answer.
    async fn stop_at_once(&mut self, confirm_by: Instant) -> Vec<NodeId> {
        let waiting = self.which(|n| n.is_open() && !n.stop_now_confirmed);
        let left = confirm_by.saturating_duration_since(Instant::now());
        let limit = left.clamp(POLL_INTERVAL, self.patience());
        let unreachable = self.stop(&waiting, true, limit).await;
        let is_over = Instant::now() >= confirm_by;
        let ids = unreachable.into_iter().map(|(i, e)| {
            let node = &mut self.nodes[i];
            if is_over {
                node.lost = true;
                node.fail(format!("no answer when it was told to stop at once: {e}"));
            }
            node.id.clone()
        });
        ids.collect()
    }

    /// Returns the agents that did not answer, and why.
    async fn stop(&mut self, which: &[usize], now: bool, limit: Duration) -> Vec<(usize, String)> {
        let mut unreachable = Vec::new();
        let request = StopRequest {
            test: self.test.clone(),
            now,
            load_ended: self.load_ended,
        };
        let answers = self
            .ask(limit, which, |client, node| {
                let (addr, request) = (node.addr.clone(), request.clone());
                Box::pin(async move { client.stop(&addr, &request).await })
            })
            .await;
        for (i, answer) in answers {
            match answer {
                Ok(()) => {
                    self.nodes[i].stop_confirmed = true;
                    self.nodes[i].stop_now_confirmed |= now;
                }
                Err(e) => {
                    tracing::warn!(node = %self.nodes[i].id, "not stopped: {e}");
                    if let NodeError::NoAnswer(why) = e {
                        unreachable.push((i, why));
                    }
                }
            }
        }
        unreachable
    }

    async fn fetch_results(&mut self) {
        // One that was lost may be back, but takes time to ask.
        let ask_lost = !self.stop_now;
        let lost = self.which(|n| n.lost && ask_lost);
        self.stop(&lost, false, self.patience()).await;
        for attempt in 1..=3 {
            let missing = self.which(|n| {
                let finished = n.phase == Some(TestPhase::Finished);
                n.result.is_none() && (finished || (n.lost && ask_lost && attempt == 1))
            });
            let test = self.test.clone();
            let answers = self
                .ask(REQUEST_TIMEOUT, &missing, |client, node| {
                    let (addr, test) = (node.addr.clone(), test.clone());
                    Box::pin(async move { client.result(&addr, &TestRequest { test }).await })
                })
                .await;
            let mut again = false;
            for (i, answer) in answers {
                let node = &mut self.nodes[i];
                let answer = answer.and_then(|mut outcome| {
                    let possible = self
                        .possible
                        .in_outcome(&mut outcome, node.report.as_deref());
                    match possible {
                        Ok(left_out) => {
                            node.leave_out(left_out);
                            Ok(outcome)
                        }
                        Err(e) => Err(NodeError::NoAnswer(format!("unusable result: {e}"))),
                    }
                });
                match answer {
                    Ok(outcome) => {
                        node.last_seen = SystemTime::now();
                        node.result = outcome.result;
                        if let Some(e) = outcome.error {
                            node.fail(e);
                        }
                    }
                    Err(NodeError::NoAnswer(_)) if attempt < 3 && !node.lost => again = true,
                    Err(e) => node.fail(format!("its result is missing: {e}")),
                }
            }
            if !again {
                break;
            }
            self.pause(POLL_INTERVAL).await;
        }
        self.publish_agents();
    }

    fn result(&mut self, elapsed: Duration) -> DistributedTestResult {
        let warmup = self.config.warmup.unwrap_or_default();
        let nodes: Vec<NodeOutcome> = self
            .nodes
            .iter()
            .map(|node| NodeOutcome {
                id: node.id.clone(),
                addr: node.addr.clone(),
                certificate: name_in(&node.certificate).cloned(),
                status: match (&node.error, node.lost) {
                    (_, true) => NodeStatus::Lost,
                    (Some(_), false) => NodeStatus::Failed,
                    (None, false) => NodeStatus::Completed,
                },
                error: node.error.clone(),
                warnings: node.all_warnings(),
                target_rps: node.pace.rps(),
                result: match (&node.result, &node.report) {
                    (Some(result), _) => result.clone(),
                    (None, Some(report)) => last_known_result(report, warmup),
                    (None, None) => NodeResult {
                        is_partial: true,
                        ..Default::default()
                    },
                },
            })
            .collect();
        let mut tally = Tally::default();
        nodes.iter().for_each(|node| tally.add(&node.result.tally));
        let used_up = |limit| tally.counts.requests >= limit;
        let sending = match self.limits.requests.is_some_and(used_up) {
            true => time_to_send_all(&nodes),
            false => nodes.iter().map(sending_secs).fold(0.0, f64::max),
        };
        let mut rate_warnings = self.control.warnings();
        rate_warnings.extend(self.holds.note(elapsed));
        DistributedTestResult {
            duration: match Duration::try_from_secs_f64(sending) {
                Ok(sending) if !sending.is_zero() => sending,
                _ => elapsed,
            },
            error: self.what_is_missing(&tally.counts),
            tally,
            nodes,
            cancelled: self.cancelled,
            rate_warnings,
        }
    }

    fn what_is_missing(&mut self, counts: &Counts) -> Option<String> {
        let mut missing: Vec<_> = self.failures().into_iter().collect();
        if self.incomplete_start {
            missing.push("the test was stopped, as not every agent has started".into());
        }
        if counts.event_log_drops > 0 {
            missing.push(format!(
                "{} requests are missing in the event logs of the agents",
                counts.event_log_drops
            ));
        }
        let without_result: Vec<_> = self
            .nodes
            .iter()
            .filter(|n| n.result.is_none() && n.has_run())
            .map(|n| n.id.to_string())
            .collect();
        if !without_result.is_empty() {
            missing.push(format!(
                "the totals only have what these agents had reported before: {}",
                without_result.join(", ")
            ));
        }
        missing.extend(self.control.finish().err());
        (!missing.is_empty()).then(|| missing.join("; "))
    }

    // --- Common --------------------------------------------------------------

    /// Names each agent that failed and why.
    fn failures(&self) -> Option<String> {
        let failures: Vec<String> = self
            .nodes
            .iter()
            .filter_map(|n| Some(format!("{} ({}): {}", n.id, n.addr, n.error.as_ref()?)))
            .collect();
        (!failures.is_empty()).then(|| {
            format!(
                "{} of {} agents failed: {}",
                failures.len(),
                self.nodes.len(),
                failures.join("; ")
            )
        })
    }

    fn counts(&self) -> Counts {
        let mut sum = Counts::default();
        for node in &self.nodes {
            sum += node.counts();
        }
        sum
    }

    /// How long to wait for one agent outside of the control loop. The leases of
    /// the others go on meanwhile.
    fn patience(&self) -> Duration {
        self.lease / 5
    }

    fn rate_request(&self, node: &Node, seq: u64) -> RateRequest {
        RateRequest {
            test: self.test.clone(),
            seq,
            rps: node.pace.rps(),
            max_requests: self.limits.requests.map(|_| node.allowed),
            heard_ms: node.reported_at_ms,
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn which(&self, f: impl Fn(&Node) -> bool) -> Vec<usize> {
        (0..self.nodes.len())
            .filter(|&i| f(&self.nodes[i]))
            .collect()
    }

    /// Ask some agents something, all at once, and wait at most `limit`.
    async fn ask<T: 'static>(
        &mut self,
        limit: Duration,
        whom: &[usize],
        request: impl Fn(Rc<C>, &Node) -> LocalBoxFuture<'static, std::result::Result<T, NodeError>>,
    ) -> Answers<T> {
        let requests = self.requests(limit, whom, request);
        self.while_obeying(requests).await
    }

    fn requests<T: 'static>(
        &self,
        limit: Duration,
        whom: &[usize],
        request: impl Fn(Rc<C>, &Node) -> LocalBoxFuture<'static, std::result::Result<T, NodeError>>,
    ) -> LocalBoxFuture<'static, Answers<T>> {
        let requests: Vec<_> = whom
            .iter()
            .map(|&i| {
                let answer = request(self.client.clone(), &self.nodes[i]);
                async move { (i, within(limit, answer).await) }
            })
            .collect();
        Box::pin(join_all(requests))
    }

    fn report_requests(
        &self,
        limit: Duration,
        whom: &[usize],
    ) -> LocalBoxFuture<'static, Answers<TestReport>> {
        self.requests(limit, whom, |client, node| {
            let addr = node.addr.clone();
            let request = ReportRequest {
                test: self.test.clone(),
                heard_ms: node.reported_at_ms,
                details: self.live.as_ref().and_then(|live| live.wants(&node.id)),
            };
            Box::pin(async move { client.report(&addr, &request).await })
        })
    }

    async fn ask_for_reports(&mut self, limit: Duration, whom: impl Fn(&Node) -> bool) {
        let requests = self.report_requests(limit, &self.which(whom));
        let answers = self.while_obeying(requests).await;
        self.take_reports(answers);
    }

    fn take_reports(&mut self, answers: Answers<TestReport>) {
        for (i, answer) in answers {
            let node = &mut self.nodes[i];
            // An agent that only sends nonsense is as good as lost.
            let answer = answer.and_then(|mut report| {
                let usable = match report.test == self.test {
                    true => self.possible.in_report(&mut report),
                    false => Err(format!("it is about {}", report.test)),
                };
                match usable {
                    Ok(left_out) => {
                        node.leave_out(left_out);
                        Ok(report)
                    }
                    Err(e) => Err(NodeError::NoAnswer(format!("unusable report: {e}"))),
                }
            });
            match answer {
                Ok(report) => {
                    node.reported = Instant::now();
                    node.last_seen = SystemTime::now();
                    // Never back, or the agent's lease would be longer than the
                    // leader assumes.
                    node.reported_at_ms = node.reported_at_ms.max(report.at_ms);
                    node.phase = node.phase.max(Some(report.phase));
                    node.workers = report.workers;
                    if let Some(window) = report.window {
                        node.log_first_errors(&window);
                        node.report = Some(Arc::new(window));
                    }
                    if let (Some(live), Some(details)) = (&self.live, report.details) {
                        live.take(&node.id, details);
                    }
                    for warning in report.warnings {
                        let warning = printable(&warning).into_owned();
                        let known: usize = node.warnings.iter().map(String::len).sum();
                        let fits = known + warning.len() <= MAX_WARNING_BYTES
                            && node.warnings.len() < MAX_WARNINGS;
                        if node.warnings.contains(&warning) {
                            continue;
                        }
                        if !fits {
                            node.leave_out([WARNINGS].into());
                            continue;
                        }
                        // They are long, and this is what one has to know first.
                        tracing::warn!("{} ({}): {warning}", node.id, node.addr);
                        node.warnings.push(warning);
                    }
                    if let Some(e) = report.error {
                        node.invalid |= report.invalid && node.error.is_none();
                        node.fail(e);
                    }
                }
                Err(NodeError::Refused {
                    code: RefusalCode::WrongTest,
                    message,
                }) => {
                    node.phase = Some(TestPhase::Finished);
                    if node.accepted {
                        node.fail(format!("does not have the test any more: {message}"));
                    }
                }
                Err(e) if node.reported.elapsed() > self.lease => {
                    node.lost = true;
                    node.fail(format!("no answer for {:?}: {e}", self.lease));
                }
                Err(e) => tracing::warn!(node = %node.id, "no report: {e}"),
            }
        }
        self.publish_agents();
    }

    /// What all agents together did most recently.
    fn window(&self, summary: &MetricsSummary) -> Window {
        let running = self.nodes.iter().filter(|n| n.is_running());
        let reports = running.filter_map(|n| Some((n, n.report.as_ref()?)));
        let mut capacity = Some(0);
        let mut parts = Vec::new();
        for (node, report) in reports {
            let info = &report.saturation;
            // Without a limit on one, there is none for all.
            capacity = capacity
                .filter(|_| info.in_flight_capacity > 0)
                .map(|sum| sum + info.in_flight_capacity);
            let window = self.windows.of(&node.id);
            parts.push(NodePart {
                saturation: SaturationSection::of(info),
                requests: window.map_or(0, |w| w.requests),
                successful: window.map_or(0, |w| w.histograms.service_time.len()),
                dropped: info.backpressure_drops,
                workers: node.workers as u64,
            });
        }
        let saturation = SaturationSection::of_windows(&parts);
        let in_flight = summary.in_flight.unwrap_or(0);
        Window::new(summary, in_flight, capacity.unwrap_or(0), saturation)
    }

    fn publish_agents(&self) {
        let mut agents = self.agents.lock().unwrap();
        for (agent, node) in agents.iter_mut().zip(&self.nodes) {
            agent.state = match (node.lost, node.is_open()) {
                (true, _) => None,
                (false, true) => Some(NodeState::Running),
                (false, false) => Some(NodeState::Idle),
            };
            agent.error = node.error.clone().filter(|_| node.lost);
            agent.last_seen = Some(node.last_seen);
            // It can get another one while the test runs.
            agent.certificate = self.client.certificate(&node.addr);
        }
        self.tell(false);
    }

    /// Tell those who watch how the agents are, with a heartbeat also what they did.
    fn tell(&self, is_heartbeat: bool) {
        let Some(live) = &self.live else { return };
        let agents = self.nodes.iter().map(|node| Seen {
            id: &node.id,
            address: &node.addr,
            state: match node.phase {
                _ if node.lost => State::Lost,
                _ if node.error.is_some() => State::Failed,
                None | Some(TestPhase::Preparing) => State::Preparing,
                // It has nothing to do before the others are ready, too.
                Some(TestPhase::Ready | TestPhase::Running) => State::Running,
                Some(TestPhase::Draining) => State::Draining,
                Some(TestPhase::Finished) => State::Finished,
            },
            error: node.error.as_deref(),
            notes: &node.warnings,
            answered: node.reported,
            report: node.report.as_ref(),
        });
        live.tell(&agents.collect::<Vec<_>>(), is_heartbeat);
    }

    fn tell_control(&self) {
        let Some(live) = &self.live else { return };
        if let Some(view) = self.control.view_in_brief() {
            live.set_control(&view);
        }
    }

    fn report_progress(&mut self, elapsed: Duration) {
        self.tell(self.generating);
        let Some(on_progress) = &mut self.on_progress else {
            return;
        };
        let (mut totals, mut latencies) = (Tally::default(), LatencyBuckets::default());
        let mut agents = Vec::new();
        for node in &self.nodes {
            let known = match (&node.result, &node.report) {
                (Some(result), _) => {
                    latencies.add(&LatencyBuckets::of(&result.tally.histograms.response_time));
                    // The histograms are large, and nobody asks for them.
                    Tally {
                        histograms: LatencyHistograms::default(),
                        ..result.tally.clone()
                    }
                }
                (None, Some(report)) => {
                    let all = LatencyBuckets::of(&report.histograms.response_time);
                    let warmup = report.warmup.as_ref();
                    let warmup = warmup.map(|warmup| LatencyBuckets::of(&warmup.response_time));
                    latencies.add(&all.since(&warmup.unwrap_or_default()));
                    reported(report)
                }
                (None, None) => Tally::default(),
            };
            totals.add(&known);
            let is_running = node.is_running();
            let latest = self.windows.of(&node.id).filter(|_| is_running);
            agents.push(LiveAgent {
                id: node.id.0.clone(),
                active: is_running,
                total_requests: known.counts.requests,
                total_errors: known.counts.errors,
                target_rps: if is_running { node.pace.rps() } else { 0.0 },
                window: latest.map(|window| AgentWindow {
                    request_rate_rps: window.request_rate,
                    latency_p99_ms: quantile_ns(&window.histograms.response_time, 0.99)
                        .map(|ns| ns as f64 / 1e6),
                }),
            });
        }
        on_progress(&LiveView {
            elapsed_secs: elapsed.as_secs_f64(),
            remaining_secs: self.config.duration.saturating_sub(elapsed).as_secs_f64(),
            target_rps: if self.generating {
                self.control.rate()
            } else {
                0.0
            },
            totals: Totals::new(
                &totals.counts,
                &totals.first_errors,
                &totals.packets,
                totals.backpressure_drops,
                totals.abandoned_requests,
            ),
            window: self.latest_window.clone(),
            agents: Some(agents),
            latencies,
            controller_state: self.control.state(),
        });
    }

    async fn while_obeying<T>(&mut self, work: impl Future<Output = T>) -> T {
        let commands = self.commands.1.clone();
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                done = &mut work => return done,
                Ok(command) = commands.recv_async() => self.obey(command),
            }
        }
    }

    async fn pause(&mut self, length: Duration) {
        self.while_obeying(tokio::time::sleep(length)).await;
    }

    fn obey(&mut self, command: LeaderCommand) {
        match command {
            LeaderCommand::Cancel if self.is_decided => {}
            LeaderCommand::Cancel => self.cancelled = true,
            LeaderCommand::CancelNow => {
                self.cancelled = true;
                self.stop_now = true;
            }
            LeaderCommand::Hold(command) => {
                self.control.hold(command);
                let at = self.began.map_or(Duration::ZERO, |began| began.elapsed());
                self.holds.follow(&self.control, at);
                self.tell_control();
            }
            LeaderCommand::Signal { name, value, at } => {
                if let Err(e) = self.pushed_signals.push(name, value, at) {
                    tracing::warn!("{e}");
                }
            }
            LeaderCommand::UpdateController {
                action,
                params,
                reply,
            } => {
                let _ = reply.send(self.control.reconfigure(&action, &params));
                self.tell_control();
            }
            LeaderCommand::DescribeController { reply } => {
                let view = self.control.view();
                let _ = reply.send(view.ok_or_else(|| "the test has not started yet".into()));
            }
        }
    }
}

/// Whether an agent shows signs that it cannot send as much as it should, so that
/// others can do better.
///
/// A lack of connections alone is none, even if requests are given up. The others
/// have as many per worker and would not do better, and the result should not depend
/// on how far each agent is from the target.
fn is_overloaded(saturation: &SaturationInfo) -> bool {
    saturation.assessment.is_client_saturated()
}

/// How long all agents together can be busy with a test, and a bit more: until then, nobody
/// may lose the right to end it.
pub(crate) fn longest(test: &TestConfig) -> Duration {
    let parts = [
        EARLIER_TEST_TIMEOUT,
        LEADER_START_TIMEOUT,
        test.duration,
        STRAGGLER_GRACE,
        time_to_finish(test),
        REQUEST_TIMEOUT,
    ];
    parts
        .into_iter()
        .fold(Duration::ZERO, Duration::saturating_add)
}

/// How long an agent may be busy after its load has ended.
fn time_to_finish(test: &TestConfig) -> Duration {
    // The threads of an agent may be busy with a plugin for that long.
    let plugin = test.plugin.as_ref();
    let plugin_step = plugin.map_or(Duration::ZERO, |p| p.limits.longest_step());
    let lease = lease_for(test.control_interval);
    test.effective_drain_timeout() + lease + plugin_step + FINISH_MARGIN
}

fn sending_secs(node: &NodeOutcome) -> f64 {
    node.result.duration_secs
}

/// How long it took to send a limited number of requests, in seconds: until the
/// next request of the cluster would have been due.
///
/// The time of a node lasts until its own next request would have been due. The
/// first of these is the next one of the cluster, as the workers of all nodes take
/// turns. But a node can have had more requests to send than the others, or be
/// behind them, and all requests were sent within the time.
fn time_to_send_all(nodes: &[NodeOutcome]) -> f64 {
    // The time of any other node ends with its last report.
    let on_time = nodes.iter().filter(|n| n.status == NodeStatus::Completed);
    let next_due = on_time.map(sending_secs).reduce(f64::min);
    let last_sent = nodes.iter().map(|n| n.result.last_sent_secs);
    last_sent.fold(next_due.unwrap_or(0.0), f64::max)
}

/// What is known about a node that did not deliver its result.
fn last_known_result(report: &WindowReport, warmup: Duration) -> NodeResult {
    let duration_secs = (report.elapsed_secs - warmup.as_secs_f64()).max(0.0);
    NodeResult {
        // Not known, and only needed for figures that are missing as well.
        workers: 0,
        duration_secs,
        // It was sending until then.
        last_sent_secs: duration_secs,
        tally: Tally {
            histograms: match &report.warmup {
                Some(warmup) => report.histograms.since(warmup).unwrap_or_default(),
                None => report.histograms.clone(),
            },
            ..reported(report)
        },
        saturation: report.saturation.clone(),
        is_partial: true,
    }
}

/// What a report says about the requests since the warmup, apart from their latencies.
fn reported(report: &WindowReport) -> Tally {
    Tally {
        counts: report.measured,
        backpressure_drops: report.backpressure_drops,
        packets: report.packets,
        header_counts: report.header_counts.clone(),
        first_errors: report.first_errors.clone(),
        // Only the result has these.
        abandoned_requests: None,
        latency_overflow_count: None,
        stuck_threads: None,
        histograms: LatencyHistograms::default(),
    }
}

/// The time that the runtime goes by.
struct RuntimeClock;

impl Clock for RuntimeClock {
    fn now(&self) -> std::time::Instant {
        Instant::now().into_std()
    }
}

/// What the leader's rate controller has to expect.
fn control_timing(test: &TestConfig) -> netanvil_core::ControlTiming {
    netanvil_core::ControlTiming {
        control_interval: test.control_interval,
        // The latest window that an agent can report ended up to one interval
        // ago, and the one in which the rate changed shows the old rate in part.
        metrics_delay: REPORT_INTERVAL * 2,
        request_timeout: test.request_timeout(),
        test_duration: test.duration,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_known_result_of_a_lost_agent_leaves_the_warmup_out() {
        let mut warmup = LatencyHistograms::default();
        warmup.response_time.record_n(1_000_000, 30).unwrap();
        let mut histograms = warmup.clone();
        histograms.response_time.record_n(5_000_000, 70).unwrap();
        let requests = |requests| Counts {
            requests,
            ..Default::default()
        };
        let mut report = WindowReport {
            elapsed_secs: 12.0,
            totals: requests(100),
            measured: requests(70),
            histograms,
            warmup: Some(warmup),
            ..Default::default()
        };
        report.packets.sent = 80;
        report.packets.lost = 9;
        let result = last_known_result(&report, Duration::from_secs(5));
        assert_eq!(result.tally.packets, report.packets);
        // So that nobody takes its last window for the whole test.
        assert!(result.is_partial);
        assert_eq!(result.duration_secs, 7.0);
        assert_eq!(result.tally.counts.requests, 70);
        assert_eq!(result.tally.histograms.response_time.len(), 70);
        assert!(result.tally.histograms.response_time.min() > 4_000_000);

        report.warmup = None;
        let result = last_known_result(&report, Duration::ZERO);
        assert_eq!(result.tally.histograms.response_time.len(), 100);
    }

    #[test]
    fn a_few_requests_take_as_long_as_on_one_node() {
        // Until the next request of a node is due, and when it sent its last one.
        let time = |nodes: &[(f64, f64)]| {
            let nodes = nodes
                .iter()
                .map(|&(duration_secs, last_sent_secs)| NodeOutcome {
                    id: NodeId("a".into()),
                    addr: "a:1".into(),
                    certificate: None,
                    status: NodeStatus::Completed,
                    error: None,
                    warnings: Vec::new(),
                    target_rps: 1.0,
                    result: NodeResult {
                        duration_secs,
                        last_sent_secs,
                        ..Default::default()
                    },
                });
            nodes.collect::<Vec<_>>()
        };
        let near = |nodes: &[NodeOutcome], expected: f64| {
            let actual = time_to_send_all(nodes);
            assert!((actual - expected).abs() < 1e-6, "{actual}, not {expected}");
        };
        near(&time(&[(0.75, 0.5)]), 0.75);
        // Three requests at 2 rps, and five at 1 rps.
        near(&time(&[(2.0, 1.0), (1.5, 0.5)]), 1.5);
        near(&time(&[(6.0, 3.0), (7.0, 4.0), (5.0, 2.0)]), 5.0);
        // One request for each of three nodes with one, two and three workers. At
        // 2 rps, a worker has one every 3 seconds, and those of a node are
        // neighbours: the second one of node b is due before the only one of c.
        near(&time(&[(3.0, 0.0), (1.0, 0.5), (2.0, 1.5)]), 1.5);
        // One was behind, and one had more to send than the other.
        near(&time(&[(9.0, 9.0), (3.0, 2.9)]), 9.0);
        near(&time(&[(9.0, 8.9), (3.0, 2.9)]), 8.9);
        // One was lost early. The others did its part.
        let mut lost = time(&[(0.0, 0.0), (4.0, 3.5), (4.5, 4.0)]);
        lost[0].status = NodeStatus::Lost;
        near(&lost, 4.0);
        lost.truncate(1);
        near(&lost, 0.0);
    }

    #[test]
    fn the_controller_is_told_how_late_metrics_of_agents_are() {
        let mut test = TestConfig {
            control_interval: Duration::from_secs(5),
            duration: Duration::from_secs(600),
            ..Default::default()
        };
        test.timeout = Some(Duration::from_secs(7));
        let timing = control_timing(&test);
        assert_eq!(timing.control_interval, Duration::from_secs(5));
        // Agents measure once per second, whatever the control interval.
        assert_eq!(timing.metrics_delay, Duration::from_secs(2));
        assert_eq!(timing.request_timeout, Duration::from_secs(7));
        assert_eq!(timing.test_duration, Duration::from_secs(600));
    }
}
