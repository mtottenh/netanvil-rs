//! Runs one test on several agents.
//!
//! Works like the local `Coordinator`: once per control interval it merges what
//! the agents measured, asks the rate controller for a rate and splits that
//! between the agents. `docs/architecture.md` describes the protocol.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::future::{join, join_all, LocalBoxFuture};
use netanvil_metrics::LatencyHistograms;
use netanvil_proto::cluster::{
    lease_for, Counts, NodeDescription, NodeResult, PrepareRequest, RateRequest, RefusalCode,
    TestPhase, TestRef, TestReport, TestRequest, WindowReport, PROTOCOL_VERSION, RELEASE,
};
use netanvil_proto::LEADER_START_TIMEOUT;
use netanvil_types::{
    ControllerView, HoldCommand, HoldState, MetricsSummary, NetAnvilError, NodeId, NodeState,
    RateConfig, RateController, Result, SaturationAssessment, SaturationInfo, SignalStore,
    TestConfig, MIN_RPS,
};

use tokio::time::Instant;

use crate::allocation::{allocate, Capacity};
use crate::client::{NodeClient, NodeError};
use crate::node_window::NodeWindows;

/// Length of the agents' measurement windows.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Limit for requests outside of the control loop.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Time between two looks at an agent that is getting ready or finishing.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long the other agents may take to say that they cannot run a test either.
const MORE_FAILURES: Duration = Duration::from_secs(1);
/// How much later than the leader an agent may consider its time to be up.
const STRAGGLER_GRACE: Duration = Duration::from_secs(2);
/// Added to the time that an agent needs to finish.
const FINISH_MARGIN: Duration = Duration::from_secs(5);
/// How fast the limit of an agent that was saturated is raised, per window.
const LIMIT_GROWTH: f64 = 1.1;

/// Async signal source: called each tick to get external signals.
pub type AsyncSignalSource =
    Box<dyn FnMut() -> Pin<Box<dyn Future<Output = Vec<(String, f64)>> + Send>> + Send>;

/// Creates the rate controller when load generation starts.
type ControllerFactory = Box<dyn FnOnce(std::time::Instant) -> Result<Box<dyn RateController>>>;

/// Something to do for a test while it runs. Carried out promptly, whatever the
/// coordinator is waiting for.
pub enum LeaderCommand {
    /// End the test and keep the result so far.
    Cancel,
    Hold(HoldCommand),
    Signal {
        name: String,
        value: f64,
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

/// An agent as the leader last saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentStatus {
    /// The address if the agent has never answered.
    pub id: NodeId,
    /// Where the leader reaches the agent.
    pub addr: String,
    pub cores: usize,
    /// `None` if it does not answer.
    pub state: Option<NodeState>,
    pub last_seen: Option<SystemTime>,
}

/// Progress of a test, sent after every tick and at the end.
#[derive(Debug, Clone)]
pub struct DistributedProgressUpdate {
    pub elapsed: Duration,
    pub remaining: Duration,
    pub target_rps: f64,
    /// Totals of all nodes since the end of the warmup.
    pub counts: Counts,
    /// Nodes that are generating load.
    pub active_nodes: usize,
    /// What all nodes together did most recently.
    pub window: MetricsSummary,
    pub per_node: Vec<NodeProgress>,
    /// Controller-specific state for Prometheus gauges (e.g., ramp ceiling).
    pub controller_state: Vec<(&'static str, f64)>,
}

#[derive(Debug, Clone)]
pub struct NodeProgress {
    pub id: NodeId,
    pub active: bool,
    pub counts: Counts,
    pub current_rps: f64,
    pub target_rps: f64,
    /// Of the latest window, `None` without completed requests.
    pub latency_p99_ns: Option<u64>,
}

/// Result of a distributed test.
#[derive(Debug, Clone)]
pub struct DistributedTestResult {
    /// How long load was generated.
    pub duration: Duration,
    pub counts: Counts,
    /// Requests without an outcome when the drain timeout expired.
    pub abandoned_requests: u64,
    pub histograms: LatencyHistograms,
    pub nodes: Vec<NodeOutcome>,
    pub cancelled: bool,
    /// Why this is not the result of the test that was asked for: names each
    /// agent that did not run it to the end.
    pub error: Option<String>,
}

/// What became of a test on one agent.
#[derive(Debug, Clone)]
pub struct NodeOutcome {
    pub id: NodeId,
    pub addr: String,
    pub status: NodeStatus,
    pub error: Option<String>,
    pub target_rps: f64,
    /// From the agent's last report if it could not deliver its result.
    pub result: NodeResult,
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
    cores: usize,
    workers: usize,
    /// `None` until the agent was asked to prepare the test.
    phase: Option<TestPhase>,
    /// Silent for longer than its lease. By then it has ended the test.
    lost: bool,
    error: Option<String>,
    last_heard: Instant,
    last_seen: SystemTime,
    report: Option<WindowReport>,
    result: Option<NodeResult>,
    stop_confirmed: bool,
    rps: f64,
    /// See [`Capacity::limit`].
    limit: Option<f64>,
}

impl Node {
    fn heard(&mut self) {
        self.last_heard = Instant::now();
        self.last_seen = SystemTime::now();
    }

    /// Whether the test may still occupy the agent.
    fn is_open(&self) -> bool {
        !self.lost && self.phase.is_some_and(|p| p != TestPhase::Finished)
    }

    fn is_running(&self) -> bool {
        !self.lost && self.phase == Some(TestPhase::Running)
    }

    fn fail(&mut self, why: String) {
        if self.error.is_none() {
            tracing::error!(node = %self.id, "{why}");
            self.error = Some(why);
        }
    }

    fn counts(&self) -> Counts {
        match (&self.result, &self.report) {
            (Some(result), _) => result.counts,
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
    /// The agents have to be stopped.
    Stop,
}

type Answers<T> = Vec<(usize, std::result::Result<T, NodeError>)>;

type ProgressCallback = Box<dyn FnMut(&DistributedProgressUpdate)>;

/// Orchestrates one load test across multiple agents.
pub struct DistributedCoordinator<C> {
    client: Rc<C>,
    addrs: Vec<String>,
    config: TestConfig,
    test: TestRef,
    lease: Duration,
    nodes: Vec<Node>,
    agents: Arc<Mutex<Vec<AgentStatus>>>,
    /// Sequence number of the last rate that was sent.
    seq: u64,
    /// The total rate.
    rps: f64,
    new_controller: Option<ControllerFactory>,
    /// Present from the start of load generation.
    controller: Option<Box<dyn RateController>>,
    windows: NodeWindows,
    latest_window: MetricsSummary,
    signal_source: Option<AsyncSignalSource>,
    pushed_signals: SignalStore,
    hold: HoldState,
    commands: (flume::Sender<LeaderCommand>, flume::Receiver<LeaderCommand>),
    cancelled: bool,
    on_progress: Option<ProgressCallback>,
}

impl<C: NodeClient + 'static> DistributedCoordinator<C> {
    /// A test on the agents at `addrs`, which have to be `HOST:PORT`.
    pub fn new(client: C, addrs: Vec<String>, config: TestConfig, test: TestRef) -> Self {
        let rate = config.rate.clone();
        let trace = config.control_trace.clone();
        let timing = control_timing(&config);
        let new_controller = move |start| {
            let clock = netanvil_core::clock::system_clock();
            netanvil_core::build_rate_controller(&rate, &timing, start, clock, trace.as_deref())
        };
        Self {
            client: Rc::new(client),
            addrs,
            test,
            lease: lease_for(config.control_interval),
            nodes: Vec::new(),
            agents: Arc::default(),
            seq: 0,
            rps: 0.0,
            new_controller: Some(Box::new(new_controller)),
            controller: None,
            windows: NodeWindows::new(config.response_signal_headers.clone()),
            latest_window: MetricsSummary::default(),
            signal_source: None,
            pushed_signals: Default::default(),
            hold: HoldState::Released,
            commands: flume::unbounded(),
            cancelled: false,
            on_progress: None,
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

    pub fn on_progress(&mut self, f: impl FnMut(&DistributedProgressUpdate) + 'static) {
        self.on_progress = Some(Box::new(f));
    }

    /// Where to keep the state of the agents up to date.
    pub fn set_agents(&mut self, agents: Arc<Mutex<Vec<AgentStatus>>>) {
        self.agents = agents;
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
        self.connect().await?;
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
        let end = self.generate_load(started).await;
        let elapsed = started.elapsed().min(self.config.duration);
        self.wind_down(end).await;
        self.fetch_results().await;
        self.rps = 0.0;
        self.report_progress(elapsed);
        Ok(self.result(elapsed))
    }

    // --- Before the load -----------------------------------------------------

    /// Find out who the agents are.
    async fn connect(&mut self) -> Result<()> {
        if self.addrs.is_empty() {
            return Err(NetAnvilError::Other("no agents to run the test on".into()));
        }
        let (client, addrs) = (self.client.clone(), self.addrs.clone());
        let answers = self
            .while_obeying(join_all(addrs.iter().map(|addr| {
                let client = client.clone();
                async move { within(REQUEST_TIMEOUT, client.describe(addr)).await }
            })))
            .await;

        let mut problems = Vec::new();
        let mut agents = Vec::new();
        let mut instances: Vec<(String, String)> = Vec::new();
        for (addr, answer) in addrs.iter().zip(answers) {
            let description = match answer {
                Ok(description) => description,
                Err(e) => {
                    problems.push(format!("{addr}: {e}"));
                    agents.push(AgentStatus {
                        id: NodeId(addr.clone()),
                        addr: addr.clone(),
                        cores: 0,
                        state: None,
                        last_seen: None,
                    });
                    continue;
                }
            };
            agents.push(AgentStatus {
                id: description.node.id.clone(),
                addr: addr.clone(),
                cores: description.node.cores,
                state: Some(description.node.state),
                last_seen: Some(SystemTime::now()),
            });
            if let Err(problem) = check_version(&description) {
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
            instances.push((description.instance, addr.clone()));
            let node = description.node;
            tracing::info!(id = %node.id, cores = node.cores, "found agent at {addr}");
            self.nodes.push(Node {
                id: node.id,
                addr: addr.clone(),
                cores: node.cores,
                workers: node.cores,
                phase: None,
                lost: false,
                error: None,
                last_heard: Instant::now(),
                last_seen: SystemTime::now(),
                report: None,
                result: None,
                stop_confirmed: false,
                rps: 0.0,
                limit: None,
            });
        }
        *self.agents.lock().unwrap() = agents;
        if problems.is_empty() {
            return Ok(());
        }
        Err(NetAnvilError::Other(format!(
            "{} of {} agents cannot take part in the test: {}",
            problems.len(),
            addrs.len(),
            problems.join("; ")
        )))
    }

    /// Get every agent to generate load. Returns when that began. On an error,
    /// agents may be left with the test in any phase.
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
        self.rps = match self.hold {
            HoldState::Held { rps } => rps,
            HoldState::Released => controller.current_rate(),
        };
        self.controller = Some(controller);
        let everyone: Vec<usize> = (0..self.nodes.len()).collect();
        self.share_out(&everyone);
        let seq = self.next_seq();
        let test = self.test.clone();
        let answers = self
            .ask(REQUEST_TIMEOUT, &everyone, |client, node| {
                let (addr, rps, test) = (node.addr.clone(), node.rps, test.clone());
                Box::pin(async move { client.start(&addr, &RateRequest { test, seq, rps }).await })
            })
            .await;
        for (i, answer) in answers {
            let node = &mut self.nodes[i];
            match answer {
                Ok(()) => {
                    node.heard();
                    node.phase = Some(TestPhase::Running);
                }
                Err(e) => node.fail(e.to_string()),
            }
        }
        self.check_everyone_takes_part()?;
        self.publish_agents();
        Ok(started)
    }

    async fn prepare(&mut self) -> Result<()> {
        let request = Rc::new(PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: RELEASE.into(),
            test: self.test.clone(),
            lease_ms: self.lease.as_millis() as u64,
            config: self.config_for_agents(),
        });
        let everyone: Vec<usize> = (0..self.nodes.len()).collect();
        // The configuration can contain a large plugin.
        let answers = self
            .ask(LEADER_START_TIMEOUT / 2, &everyone, |client, node| {
                let (addr, request) = (node.addr.clone(), request.clone());
                Box::pin(async move { client.prepare(&addr, &request).await })
            })
            .await;
        for (i, answer) in answers {
            let node = &mut self.nodes[i];
            match answer {
                Ok(()) => {
                    node.heard();
                    node.phase = Some(TestPhase::Preparing);
                }
                Err(e) => {
                    // The agent may have got the request, so it has to be
                    // stopped. One that has refused is not touched any more.
                    if matches!(e, NodeError::NoAnswer(_)) {
                        node.phase = Some(TestPhase::Preparing);
                    }
                    node.fail(e.to_string());
                }
            }
        }
        self.check_everyone_takes_part()
    }

    /// The configuration without what the leader takes care of for all agents
    /// together: the rate, limits that apply to the whole test and signals from
    /// outside.
    fn config_for_agents(&self) -> TestConfig {
        TestConfig {
            // The rate comes with the start.
            rate: RateConfig::Static { rps: 0.0 },
            control_interval: REPORT_INTERVAL,
            max_requests: None,
            autostop_threshold: None,
            refusestop_threshold: None,
            target_bytes: None,
            external_metrics_url: None,
            external_metrics_field: None,
            control_trace: None,
            ..self.config.clone()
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
            self.ask_for_reports(REQUEST_TIMEOUT, Node::is_open).await;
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
            Some(failures) => Err(NetAnvilError::Other(format!(
                "{failures} (the test was not started)"
            ))),
        }
    }

    // --- Load ----------------------------------------------------------------

    async fn generate_load(&mut self, started: Instant) -> End {
        let interval = self.config.control_interval;
        let end = started + self.config.duration;
        let mut ticker = tokio::time::interval_at(started + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let commands = self.commands.1.clone();
        loop {
            if self.cancelled {
                tracing::info!("test cancelled");
                return End::Stop;
            }
            tokio::select! {
                biased;
                Ok(command) = commands.recv_async() => self.obey(command),
                _ = tokio::time::sleep_until(end) => return End::TimeUp,
                _ = ticker.tick() => {
                    self.tick().await;
                    self.report_progress(started.elapsed());
                    if !self.nodes.iter().any(Node::is_running) {
                        tracing::warn!("no agent is generating load any more");
                        return End::Stop;
                    }
                    if self.limit_reached() {
                        return End::Stop;
                    }
                }
            }
        }
    }

    async fn tick(&mut self) {
        // A tick has two rounds of requests, so it always fits in the interval.
        let limit = self.config.control_interval / 3;
        let polled = self.signal_source.as_mut().map(|source| source());
        let polled = async move {
            match polled {
                Some(signals) => tokio::time::timeout(limit, signals)
                    .await
                    .unwrap_or_else(|_| {
                        tracing::warn!("the source of external signals is too slow");
                        Vec::new()
                    }),
                None => Vec::new(),
            }
        };
        let running = self.which(Node::is_running);
        let reports = self.report_requests(limit, &running);
        let (answers, polled) = self.while_obeying(join(reports, polled)).await;
        self.take_reports(answers);

        for node in self.nodes.iter().filter(|n| !n.is_running()) {
            self.windows.remove(&node.id);
        }
        let running: Vec<&Node> = self.nodes.iter().filter(|n| n.is_running()).collect();
        let summary = self.windows.advance(
            running
                .iter()
                .filter_map(|n| Some((&n.id, n.report.as_ref()?))),
        );

        let previous = self.rps;
        if let Some(mut summary) = summary {
            for (name, value) in polled
                .into_iter()
                .chain(self.pushed_signals.current(std::time::Instant::now()))
            {
                summary.external_signals.retain(|(k, _)| *k != name);
                summary.external_signals.push((name, value));
            }
            if !summary.external_signals.is_empty() {
                tracing::info!(signals = ?summary.external_signals, "external signals for rate controller");
            }
            self.update_limits();
            if let (HoldState::Released, Some(controller)) = (&self.hold, &mut self.controller) {
                self.rps = controller.update(&summary).target_rps;
            }
            self.latest_window = summary;
        }
        if let HoldState::Held { rps } = self.hold {
            self.rps = rps;
        }
        if (self.rps - previous).abs() > 0.01 {
            tracing::info!(
                previous_rps = previous,
                new_rps = self.rps,
                error_rate = self.latest_window.error_rate,
                latency_p99_ms = self.latest_window.latency_p99_ns.unwrap_or(0) as f64 / 1e6,
                "leader rate adjustment"
            );
        }

        // Every time, since an agent may have missed the last one.
        let running = self.which(Node::is_running);
        self.share_out(&running);
        let seq = self.next_seq();
        let test = self.test.clone();
        let answers = self
            .ask(limit, &running, |client, node| {
                let (addr, rps, test) = (node.addr.clone(), node.rps, test.clone());
                Box::pin(async move {
                    client
                        .set_rate(&addr, &RateRequest { test, seq, rps })
                        .await
                })
            })
            .await;
        for (i, answer) in answers {
            match answer {
                Ok(()) => self.nodes[i].heard(),
                // The next report will tell if this is a problem.
                Err(e) => tracing::warn!(node = %self.nodes[i].id, "rate not changed: {e}"),
            }
        }
    }

    /// Learn what saturated agents are capable of.
    fn update_limits(&mut self) {
        for node in self.nodes.iter_mut().filter(|n| n.is_running()) {
            let (Some(report), Some(window)) = (&node.report, self.windows.of(&node.id)) else {
                continue;
            };
            node.limit = match report.saturation.assessment {
                SaturationAssessment::ClientSaturated | SaturationAssessment::BothSaturated => {
                    // Never so low that it could not show an improvement.
                    let achieved = window.request_rate.max(node.rps / 10.0).max(MIN_RPS);
                    Some(node.limit.unwrap_or(f64::MAX).min(achieved))
                }
                // Until it does not matter any more or the agent falls behind.
                _ => node.limit.map(|limit| limit * LIMIT_GROWTH),
            };
        }
    }

    /// Decide what each of the agents in `among` gets of the total rate.
    fn share_out(&mut self, among: &[usize]) {
        let mut capacities = Vec::with_capacity(among.len());
        for &i in among {
            let node = &self.nodes[i];
            capacities.push(Capacity {
                workers: node.workers,
                limit: node.limit,
            });
        }
        for (&i, rps) in among.iter().zip(allocate(self.rps, &capacities)) {
            let node = &mut self.nodes[i];
            node.rps = rps;
            if node.limit.is_some_and(|limit| limit > rps) {
                node.limit = None;
            }
        }
    }

    /// Whether a limit for the whole test has been reached. The same rules as
    /// in the local `Coordinator`.
    fn limit_reached(&self) -> bool {
        let counts = self.counts();
        let failed = counts.errors + counts.generator_errors;
        let reached = |limit: Option<u64>, count| limit.is_some_and(|limit| count >= limit);
        for (what, limit, count) in [
            ("max_requests", self.config.max_requests, counts.requests),
            ("autostop", self.config.autostop_threshold, failed),
            (
                "refusestop",
                self.config.refusestop_threshold,
                counts.errors,
            ),
            (
                "target_bytes",
                self.config.target_bytes,
                counts.bytes_received,
            ),
        ] {
            if reached(limit, count) {
                tracing::info!(count, "ending the test: {what} reached");
                return true;
            }
        }
        false
    }

    // --- After the load ------------------------------------------------------

    /// Wait until no agent is occupied by the test any more.
    async fn wind_down(&mut self, end: End) {
        let now = Instant::now();
        let mut stop_at = match end {
            End::Stop => now,
            End::TimeUp => now + STRAGGLER_GRACE,
        };
        let deadline = stop_at + self.config.effective_drain_timeout() + self.lease + FINISH_MARGIN;
        while self.nodes.iter().any(Node::is_open) {
            let now = Instant::now();
            if now >= deadline {
                for node in self.nodes.iter_mut().filter(|n| n.is_open()) {
                    node.fail("did not finish the test in time".into());
                }
                break;
            }
            if self.cancelled {
                stop_at = stop_at.min(now);
            }
            if now >= stop_at {
                // One that is draining has stopped by itself.
                let unstopped = self.which(|n| {
                    n.is_open() && n.phase < Some(TestPhase::Draining) && !n.stop_confirmed
                });
                self.stop(&unstopped).await;
            }
            self.ask_for_reports(REQUEST_TIMEOUT.min(self.lease), Node::is_open)
                .await;
            self.publish_agents();
            if self.nodes.iter().any(Node::is_open) {
                self.pause(POLL_INTERVAL).await;
            }
        }
    }

    async fn stop(&mut self, which: &[usize]) {
        let test = self.test.clone();
        let answers = self
            .ask(REQUEST_TIMEOUT, which, |client, node| {
                let (addr, test) = (node.addr.clone(), test.clone());
                Box::pin(async move { client.stop(&addr, &TestRequest { test }).await })
            })
            .await;
        for (i, answer) in answers {
            match answer {
                Ok(()) => self.nodes[i].stop_confirmed = true,
                Err(e) => tracing::warn!(node = %self.nodes[i].id, "not stopped: {e}"),
            }
        }
    }

    async fn fetch_results(&mut self) {
        // One that was lost may be back.
        let lost = self.which(|n| n.lost);
        self.stop(&lost).await;
        for attempt in 1..=3 {
            let missing = self.which(|n| {
                let finished = n.phase == Some(TestPhase::Finished);
                n.result.is_none() && (finished || (n.lost && attempt == 1))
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
                match answer {
                    Ok(outcome) => {
                        node.heard();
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

    fn result(&self, elapsed: Duration) -> DistributedTestResult {
        let nodes: Vec<NodeOutcome> = self
            .nodes
            .iter()
            .map(|node| NodeOutcome {
                id: node.id.clone(),
                addr: node.addr.clone(),
                status: match (&node.error, node.lost) {
                    (_, true) => NodeStatus::Lost,
                    (Some(_), false) => NodeStatus::Failed,
                    (None, false) => NodeStatus::Completed,
                },
                error: node.error.clone(),
                target_rps: node.rps,
                result: match (&node.result, &node.report) {
                    (Some(result), _) => result.clone(),
                    (None, Some(report)) => last_known_result(report),
                    (None, None) => NodeResult::default(),
                },
            })
            .collect();
        let mut counts = Counts::default();
        let mut histograms = LatencyHistograms::default();
        for node in &nodes {
            counts += node.result.counts;
            histograms.merge(&node.result.histograms);
        }
        let sending = nodes.iter().map(|n| n.result.duration_secs);
        let longest = sending.fold(0.0, f64::max);
        DistributedTestResult {
            duration: match Duration::try_from_secs_f64(longest) {
                Ok(longest) if !longest.is_zero() => longest,
                _ => elapsed,
            },
            counts,
            abandoned_requests: nodes.iter().map(|n| n.result.abandoned_requests).sum(),
            histograms,
            nodes,
            cancelled: self.cancelled,
            error: self.failures(),
        }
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
            let (addr, test) = (node.addr.clone(), self.test.clone());
            Box::pin(async move { client.report(&addr, &TestRequest { test }).await })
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
            match answer {
                Ok(report) if report.test != self.test => {
                    tracing::warn!(node = %node.id, "ignoring a report about {}", report.test);
                }
                Ok(report) => {
                    node.heard();
                    node.phase = node.phase.max(Some(report.phase));
                    node.workers = report.workers;
                    if report.window.is_some() {
                        node.report = report.window;
                    }
                    if let Some(e) = report.error {
                        node.fail(e);
                    }
                }
                Err(NodeError::Refused {
                    code: RefusalCode::WrongTest,
                    message,
                }) => {
                    node.phase = Some(TestPhase::Finished);
                    node.fail(format!("does not have the test any more: {message}"));
                }
                Err(e) if node.last_heard.elapsed() > self.lease => {
                    node.lost = true;
                    node.fail(format!("no answer for {:?}: {e}", self.lease));
                }
                Err(e) => tracing::warn!(node = %node.id, "no report: {e}"),
            }
        }
        self.publish_agents();
    }

    fn publish_agents(&self) {
        let mut agents = self.agents.lock().unwrap();
        *agents = self
            .nodes
            .iter()
            .map(|node| AgentStatus {
                id: node.id.clone(),
                addr: node.addr.clone(),
                cores: node.cores,
                state: match (node.lost, node.is_open()) {
                    (true, _) => None,
                    (false, true) => Some(NodeState::Running),
                    (false, false) => Some(NodeState::Idle),
                },
                last_seen: Some(node.last_seen),
            })
            .collect();
    }

    fn report_progress(&mut self, elapsed: Duration) {
        let Some(on_progress) = &mut self.on_progress else {
            return;
        };
        let mut counts = Counts::default();
        let per_node: Vec<NodeProgress> = self
            .nodes
            .iter()
            .map(|node| {
                let latest = self.windows.of(&node.id).filter(|_| node.is_running());
                counts += node.counts();
                NodeProgress {
                    id: node.id.clone(),
                    active: node.is_running(),
                    counts: node.counts(),
                    current_rps: latest.map_or(0.0, |w| w.request_rate),
                    target_rps: if node.is_running() { node.rps } else { 0.0 },
                    latency_p99_ns: latest.and_then(|w| {
                        netanvil_metrics::histogram::quantile_ns(&w.histograms.response_time, 0.99)
                    }),
                }
            })
            .collect();
        on_progress(&DistributedProgressUpdate {
            elapsed,
            remaining: self.config.duration.saturating_sub(elapsed),
            target_rps: self.rps,
            counts,
            active_nodes: per_node.iter().filter(|n| n.active).count(),
            window: self.latest_window.clone(),
            per_node,
            controller_state: match &self.controller {
                Some(controller) => controller.controller_state(),
                None => Vec::new(),
            },
        });
    }

    /// Wait for `work`, and carry out commands meanwhile.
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
        const NOT_YET: &str = "the test has not started yet";
        match command {
            LeaderCommand::Cancel => self.cancelled = true,
            LeaderCommand::Hold(HoldCommand::Hold(rps)) => {
                tracing::info!(rps, "rate hold engaged");
                self.hold = HoldState::Held { rps };
            }
            LeaderCommand::Hold(HoldCommand::Release) => {
                if let HoldState::Held { rps } = self.hold {
                    tracing::info!(rps, "rate hold released, resuming controller");
                    if let Some(controller) = &mut self.controller {
                        controller.resume_from(rps);
                    }
                }
                self.hold = HoldState::Released;
            }
            LeaderCommand::Signal { name, value } => {
                self.pushed_signals
                    .push(name, value, std::time::Instant::now());
            }
            LeaderCommand::UpdateController {
                action,
                params,
                reply,
            } => {
                let _ = reply.send(match &mut self.controller {
                    Some(controller) => controller.apply_update(&action, &params),
                    None => Err(NOT_YET.into()),
                });
            }
            LeaderCommand::DescribeController { reply } => {
                let held_rps = match self.hold {
                    HoldState::Held { rps } => Some(rps),
                    HoldState::Released => None,
                };
                let _ = reply.send(match &self.controller {
                    Some(controller) => Ok(ControllerView {
                        info: controller.controller_info(),
                        held: held_rps.is_some(),
                        held_rps,
                    }),
                    None => Err(NOT_YET.into()),
                });
            }
        }
    }
}

/// What is known about a node that did not deliver its result.
fn last_known_result(report: &WindowReport) -> NodeResult {
    NodeResult {
        duration_secs: report.elapsed_secs,
        counts: report.measured,
        abandoned_requests: 0,
        histograms: report.histograms.clone(),
        saturation: SaturationInfo {
            assessment: report.saturation.assessment,
            ..Default::default()
        },
    }
}

fn check_version(agent: &NodeDescription) -> std::result::Result<(), String> {
    if agent.protocol_version == PROTOCOL_VERSION {
        return Ok(());
    }
    let release = match agent.release.as_str() {
        "" => "an older release",
        release => release,
    };
    Err(format!(
        "it runs {release} with version {} of the cluster protocol, this leader runs {RELEASE} \
         with version {PROTOCOL_VERSION}; use the same release on all nodes",
        agent.protocol_version
    ))
}

async fn within<T>(
    limit: Duration,
    answer: impl Future<Output = std::result::Result<T, NodeError>>,
) -> std::result::Result<T, NodeError> {
    tokio::time::timeout(limit, answer)
        .await
        .unwrap_or_else(|_| Err(NodeError::NoAnswer(format!("no answer within {limit:?}"))))
}

/// What the leader's rate controller has to expect.
fn control_timing(test: &TestConfig) -> netanvil_core::ControlTiming {
    netanvil_core::ControlTiming {
        control_interval: test.control_interval,
        // The latest window that an agent can report ended up to one interval
        // ago, and the one in which the rate changed shows the old rate in part.
        metrics_delay: REPORT_INTERVAL * 2,
        request_timeout: test.connections.request_timeout,
        test_duration: test.duration,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_controller_is_told_how_late_metrics_of_agents_are() {
        let mut test = TestConfig {
            control_interval: Duration::from_secs(5),
            duration: Duration::from_secs(600),
            ..Default::default()
        };
        test.connections.request_timeout = Duration::from_secs(7);
        let timing = control_timing(&test);
        assert_eq!(timing.control_interval, Duration::from_secs(5));
        // Agents measure once per second, whatever the control interval.
        assert_eq!(timing.metrics_delay, Duration::from_secs(2));
        assert_eq!(timing.request_timeout, Duration::from_secs(7));
        assert_eq!(timing.test_duration, Duration::from_secs(600));
    }
}
