//! The life of a test on this node, whoever started it.
//!
//! preparing -> ready -> running -> draining -> finished. The test runs on a
//! thread of its own. The latest test is kept after it has finished, so that its
//! outcome can be fetched, and is replaced by the next one.

use std::convert::Infallible;
use std::net::IpAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use netanvil_api::SharedState;
use netanvil_core::{SendPermit, TestResult, WorkerCommand, THREAD_EXIT_TIMEOUT};
use netanvil_proto::cluster::{
    random_id, LastUse, TestPhase, TestRef, MAX_AGENT_ERROR_BYTES, MAX_LEADERS,
};
use netanvil_proto::log::Log;
use netanvil_runner::{Hooks, Machine, PreparedTest};
use netanvil_serve::{shortened_to, Caller, Measurement, Refused, ServerTls, Service, Who};
use netanvil_types::text::printable;
use netanvil_types::{
    NetAnvilError, NodeId, NodeState, Placement, PlannedLoad, PluginLimits, SubmissionPolicy,
    TestConfig,
};

use crate::capacity::{self, LoadingThread};
use crate::details::Insight;
use crate::progress::Progress;

/// How long metrics stay visible after a test, for the last scrapes.
const METRICS_LINGER: Duration = Duration::from_secs(5);

/// How often a node looks whether the certificates still count with which somebody
/// controls its test.
const CHECK_AGAIN: Duration = Duration::from_secs(1);

/// This node and its latest test. Shared by all handlers.
#[derive(Clone)]
pub(crate) struct Agent {
    node: Arc<Mutex<Node>>,
    /// How long a test may take until it is ready.
    pub start_timeout: Duration,
    /// What tests may do on this machine.
    pub policy: SubmissionPolicy,
    /// What this process has said, if somebody may see that.
    pub log: Option<Arc<Log>>,
    /// The certificate of this agent, and the leaders that it obeys.
    pub tls: Arc<dyn ServerTls>,
    machine: Machine,
}

pub(crate) struct Node {
    pub id: NodeId,
    pub listen_addr: String,
    pub cores: usize,
    /// Tells apart agents with the same ID.
    pub instance: String,
    pub shared_state: SharedState,
    pub test: Option<Test>,
    /// The last one by each leader, the latest first.
    pub last_uses: Vec<Use>,
    /// How many tests were started, which numbers them.
    tests_started: u64,
    /// The most that a test may ask for.
    pub max_plugin_limits: PluginLimits,
    /// Threads of earlier tests that were ended while they were loading.
    abandoned: Vec<LoadingThread>,
}

/// Who brings a test, and from where.
pub(crate) struct By {
    pub leader: Caller,
    pub address: IpAddr,
}

/// Somebody with the certificate of a leader has brought a test.
#[derive(Debug, Clone)]
pub(crate) struct Use {
    id: String,
    leader: Who,
    address: IpAddr,
    /// `None` for one that was started by hand.
    test: Option<TestRef>,
    at: (Instant, SystemTime),
}

impl Use {
    /// It happens now.
    fn new(by: &By, test: Option<TestRef>) -> Self {
        Self {
            id: random_id(),
            leader: by.leader.who().clone(),
            address: by.address,
            test,
            at: (Instant::now(), SystemTime::now()),
        }
    }

    /// For somebody who asks from this address.
    pub fn describe(&self, your_address: IpAddr) -> LastUse {
        let (at, by_the_clock) = self.at;
        // One of them stands still while the machine is suspended, and somebody can set
        // the other one back.
        let ago = at.elapsed().max(by_the_clock.elapsed().unwrap_or_default());
        LastUse {
            id: self.id.clone(),
            leader: self.leader.name.to_string(),
            serial: self.leader.serial.to_string(),
            address: self.address,
            test: self.test.clone(),
            ago_ms: ago.as_millis() as u64,
            your_address,
        }
    }
}

/// The latest test.
pub(crate) struct Test {
    number: u64,
    /// `None` for a test that was started by hand.
    pub owner: Option<Owner>,
    /// What this node calls this use of it.
    pub use_id: String,
    /// The last use before, by the same leader.
    pub used_before: Option<Use>,
    /// Who has controlled this test so far. A leader can get another certificate while it
    /// runs. Each one is there once, whatever comes with it: there are only as many as the
    /// CA has signed, but with others beside it, one can be shown in countless ways.
    leaders: Vec<Caller>,
    pub phase: TestPhase,
    /// The configuration is still being prepared, and the thread cannot be told
    /// to stop: a plugin may take long to load.
    loading: bool,
    /// Kept after the test was ended while it was loading.
    thread: Option<LoadingThread>,
    pub workers: usize,
    pub commands: flume::Sender<WorkerCommand>,
    /// Lets the ready test begin. `None` if it begins by itself.
    gate: Option<flume::Sender<Placement>>,
    /// Sequence number of the last rate command.
    pub last_seq: u64,
    pub progress: Progress,
    /// For those who look at the test.
    pub insight: Insight,
    /// Why this node ended the test, if it did so on its own account.
    abandoned_because: Option<String>,
    /// The engine was told to stop.
    stopping: bool,
    /// And not to wait for anything.
    stopping_now: bool,
    /// Somebody at this node has asked for that, before the end or after.
    asked_to_stop: bool,
    /// Limits of this machine that matter for the test.
    pub warnings: Vec<String>,
    /// Present once finished.
    pub outcome: Option<Outcome>,
}

/// The leader that a test belongs to.
pub(crate) struct Owner {
    pub test: TestRef,
    pub lease: Duration,
    /// When this node accepted the test. Its reports count from then.
    pub accepted: Instant,
    /// Lasts until the lease ends. Also limits the number of requests.
    permit: SendPermit,
}

impl Owner {
    fn new(test: TestRef, lease: Duration) -> Self {
        let accepted = Instant::now();
        Self {
            test,
            lease,
            accepted,
            permit: SendPermit::until(accepted + lease),
        }
    }
}

/// A test that failed can still have a result.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub result: Option<TestResult>,
    pub error: Option<String>,
    /// The error is one of the configuration.
    pub invalid: bool,
}

impl Node {
    pub fn state(&self) -> NodeState {
        match self.active_test() {
            Some(_) => NodeState::Running,
            None if self.is_blocked() => NodeState::Failed,
            None => NodeState::Idle,
        }
    }

    /// How many threads of earlier tests are still in the way, at least this long
    /// after their test. They would take their cores from every other test.
    fn stuck_threads(&self, since: Duration) -> usize {
        let latest = self.test.as_ref().and_then(|t| t.thread.as_ref());
        netanvil_core::leftover_threads(since)
            + capacity::stuck(self.abandoned.iter().chain(latest))
    }

    /// Whether the node cannot take a test although it has none.
    pub fn is_blocked(&self) -> bool {
        self.active_test().is_none() && self.stuck_threads(THREAD_EXIT_TIMEOUT) > 0
    }

    /// Remember that somebody uses this node now. Returns the last use by the same leader.
    fn note_use(&mut self, new: Use) -> Option<Use> {
        let mut all = self.last_uses.iter();
        let last = all.position(|last| last.leader.is(&new.leader));
        let last = last.map(|i| self.last_uses.remove(i));
        self.last_uses.insert(0, new);
        self.last_uses.truncate(MAX_LEADERS);
        last
    }

    /// The test that occupies this node.
    pub fn active_test(&self) -> Option<&Test> {
        self.test.as_ref().filter(|t| !t.is_finished())
    }

    /// Test `number`, unless it has been replaced or has finished.
    fn unfinished(&mut self, number: u64) -> Option<&mut Test> {
        self.test
            .as_mut()
            .filter(|t| t.number == number && !t.is_finished())
    }
}

impl Test {
    pub fn is_finished(&self) -> bool {
        self.phase == TestPhase::Finished
    }

    /// Whose test this is, for messages.
    pub fn describe(&self) -> String {
        match &self.owner {
            Some(owner) => owner.test.to_string(),
            None => "a test that was started by hand".into(),
        }
    }

    /// Takes effect at once, unlike a rate.
    pub fn allow_requests(&self, total: Option<u64>) {
        if let (Some(owner), Some(total)) = (&self.owner, total) {
            owner.permit.allow_requests(total);
        }
    }

    /// This leader goes on with the test, which so can last as long as the certificate that
    /// it uses now.
    pub fn continue_for(&mut self, leader: &Caller) {
        let own = |leader: &Caller| leader.certificates().first().cloned();
        match self.leaders.iter_mut().find(|l| own(l) == own(leader)) {
            Some(known) => *known = leader.clone(),
            None => self.leaders.push(leader.clone()),
        }
    }

    /// The leader has received the report from this time after the test was
    /// accepted. Has no effect once the lease has ended.
    pub fn renew_lease(&mut self, heard: Duration) {
        if self.lease_has_ended() {
            return;
        }
        if let Some(owner) = &self.owner {
            // Not longer than a report from now would.
            let heard = heard.min(owner.accepted.elapsed());
            owner.permit.extend(owner.accepted + heard + owner.lease);
        }
    }

    /// Whether this node stopped sending because its leader is gone.
    pub fn lease_has_ended(&self) -> bool {
        self.owner.as_ref().is_some_and(|o| o.permit.has_expired())
    }

    /// End the test if its lease has ended. One that has already stopped
    /// sending needs no lease.
    pub fn check_lease(&mut self) {
        let Some(owner) = &self.owner else { return };
        let lease = owner.lease;
        if self.phase < TestPhase::Draining && self.lease_has_ended() {
            self.abandon(format!("no contact with the leader for {lease:?}"));
        }
    }

    /// Whether it sends no more requests, or was told to stop.
    pub fn is_ending(&self) -> bool {
        self.stopping || self.phase >= TestPhase::Draining
    }

    /// Whether this node is ending the test on its own account.
    pub fn is_abandoned(&self) -> bool {
        self.abandoned_because.is_some()
    }

    fn finish(&mut self, outcome: Outcome) {
        self.phase = TestPhase::Finished;
        self.gate = None;
        let abandoned = self.abandoned_because.take();
        self.outcome = Some(Outcome {
            invalid: outcome.invalid && abandoned.is_none(),
            error: abandoned.or(outcome.error),
            ..outcome
        });
    }

    /// End the test. It takes until the end of the drain to finish, but one that
    /// is still loading frees the node at once.
    pub fn stop(&mut self) {
        self.end_with(WorkerCommand::Stop);
    }

    /// Same, but the load has come to its end: a worker that is behind still sends
    /// what was due before.
    pub fn end_load(&mut self) {
        self.end_with(WorkerCommand::EndLoad);
    }

    fn end_with(&mut self, command: WorkerCommand) {
        if self.is_finished() {
            return;
        }
        if self.loading {
            self.finish(Outcome {
                error: self.stopped_early(),
                ..Default::default()
            });
        } else {
            self.stopping = true;
            let _ = self.commands.send(command);
        }
    }

    /// Same, but without waiting for the requests in flight.
    pub fn stop_now(&mut self) {
        self.stop();
        if !self.is_finished() {
            self.stopping_now = true;
            let _ = self.commands.send(WorkerCommand::StopNow);
        }
    }

    /// End the test for somebody at this node, who may do so whoever has started
    /// it. The second time, it does not wait for the requests in flight any
    /// longer. A leader may just repeat a command whose answer was lost, so it
    /// has to ask for that, see [`stop_now`](Self::stop_now).
    ///
    /// The first time has no effect on a test that is ending already: whoever
    /// asked could not know that, and does not want to spoil its result.
    pub fn stop_locally(&mut self) {
        let is_second = std::mem::replace(&mut self.asked_to_stop, true);
        if self.is_ending() && !is_second {
            return;
        }
        match self.owner {
            Some(_) => self.abandon("stopped through the agent's own API"),
            None => self.stop(),
        }
        if is_second {
            self.stop_now();
        }
    }

    /// What to report if the test was stopped before it started. A leader knows
    /// that it has done so. Whoever started a test by hand still waits for it.
    fn stopped_early(&self) -> Option<String> {
        let by_hand = self.owner.is_none();
        by_hand.then(|| NetAnvilError::StoppedEarly.to_string())
    }

    /// Like [`stop`](Self::stop), but the test counts as failed.
    pub fn abandon(&mut self, reason: impl Into<String>) {
        if self.is_finished() || self.is_abandoned() {
            return;
        }
        let reason = reason.into();
        tracing::warn!(%reason, "ending the test");
        self.abandoned_because = Some(reason);
        self.stop();
    }

    /// Let the ready test begin. False if it is not waiting for that.
    pub fn begin(&mut self, placement: Placement) -> bool {
        if self.phase != TestPhase::Ready {
            return false;
        }
        let gate = self.gate.take();
        let begun = gate.is_some_and(|gate| gate.send(placement).is_ok());
        if begun {
            self.phase = TestPhase::Running;
        }
        begun
    }
}

/// Why a test was not started.
pub(crate) enum StartError {
    /// By whom.
    Busy(String),
    /// Threads of earlier tests are still running.
    Blocked(String),
    /// The configuration cannot be run on this node.
    Rejected(String),
    /// The configuration is fine but the test did not come up.
    Failed(String),
    /// The certificate of the client is not good any more.
    NotAllowed(Refused),
}

impl From<NetAnvilError> for StartError {
    fn from(e: NetAnvilError) -> Self {
        match e {
            NetAnvilError::Config(_) => Self::Rejected(e.to_string()),
            _ => Self::Failed(e.to_string()),
        }
    }
}

/// A test that is being prepared on its thread.
pub(crate) struct Launched {
    pub number: u64,
    /// Dropped without a message when the test ends before it is ready.
    ready: flume::Receiver<()>,
    /// Receives the error of a test that failed.
    error: flume::Receiver<NetAnvilError>,
}

impl Agent {
    pub fn new(
        id: NodeId,
        listen_addr: String,
        cores: usize,
        start_timeout: Duration,
        tls: Arc<dyn ServerTls>,
    ) -> Self {
        let shared_state = SharedState::new();
        shared_state.set_node_id(id.0.clone());
        Self {
            node: Arc::new(Mutex::new(Node {
                id,
                listen_addr,
                cores,
                instance: random_id(),
                shared_state,
                test: None,
                last_uses: Vec::new(),
                tests_started: 0,
                max_plugin_limits: capacity::default_plugin_limits(cores),
                abandoned: Vec::new(),
            })),
            start_timeout,
            policy: SubmissionPolicy::for_agent(None),
            log: None,
            tls,
            // Whoever has started a test keeps a connection to this agent.
            machine: Machine::this().reserve_files(1 + Service::CERTIFICATE_FILES),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, Node> {
        self.node.lock().unwrap()
    }

    /// Whether nothing else helps. A node that is busy with a test does not need one.
    pub fn needs_restart(&self) -> bool {
        self.lock().is_blocked() || self.tls.needs_restart()
    }

    /// Whether the certificate of this client still counts. To be asked just before a test
    /// starts: a large one takes a while to be read, and another one to make room.
    pub fn check_client(&self, client: &Caller) -> Result<(), Refused> {
        self.tls.check(client.certificates())
    }

    /// Whether this node can run such a test at all. Takes long for a large one, so it is
    /// up to whoever reads the test to call this, and not to [`start`](Self::start) and
    /// [`prepare`](Self::prepare).
    pub fn check(&self, config: &TestConfig) -> Result<(), StartError> {
        config.validate()?;
        self.policy.check(config)?;
        if config.plugin.is_some() {
            self.tls.may_run_code().map_err(StartError::Rejected)?;
        }
        Ok(())
    }

    /// Start a test by hand and wait until it generates load.
    ///
    /// When the wait ends early, because of the timeout or because the client
    /// went away and this future was dropped, nobody knows about the test any
    /// more, so it must not generate load.
    pub async fn start(&self, config: TestConfig, by: &By) -> Result<(), StartError> {
        self.wait_until_free().await;
        self.check_client(&by.leader)
            .map_err(StartError::NotAllowed)?;
        let load = config.planned_load();
        let launched = self.launch(config, load, None, by)?;
        let mut guard = AbandonOnDrop {
            agent: self,
            number: Some(launched.number),
        };
        let result = self.await_ready(launched).await;
        guard.number = None;
        result
    }

    /// Prepare a test for a leader, which has to start it and to confirm a
    /// report at least once per `lease`. Returns at once.
    pub fn prepare(
        &self,
        config: TestConfig,
        load: PlannedLoad,
        test: TestRef,
        lease: Duration,
        by: &By,
    ) -> Result<(), StartError> {
        let launched = self.launch(config, load, Some(Owner::new(test, lease)), by)?;
        let number = launched.number;
        let agent = self.clone();
        tokio::spawn(async move {
            // A failure is part of the outcome that the leader asks for.
            let _ = agent.await_ready(launched).await;
        });
        tokio::spawn(self.clone().watch_lease(number));
        Ok(())
    }

    /// Give a test that ends at once, and the threads of earlier ones, a chance to end. A
    /// test that starts after that does not wait again for their CPUs: it is refused if any
    /// are left.
    pub async fn wait_until_free(&self) {
        let deadline = Instant::now() + THREAD_EXIT_TIMEOUT;
        let in_the_way = || {
            let node = self.lock();
            match node.active_test() {
                Some(test) => test.stopping_now,
                None => node.stuck_threads(Duration::ZERO) > 0,
            }
        };
        while in_the_way() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// End every test as soon as none of the certificates counts any more with which
    /// somebody has controlled it.
    pub async fn watch_certificates(self) -> Infallible {
        loop {
            self.check_certificates();
            tokio::time::sleep(CHECK_AGAIN).await;
        }
    }

    /// The same now. Such a test would go on for as long as somebody has wanted who may not
    /// want anything here any more, and nobody else could use this node.
    pub fn check_certificates(&self) {
        let mut node = self.lock();
        let test = node.test.as_mut();
        let Some(test) = test.filter(|test| !test.is_finished() && !test.stopping_now) else {
            return;
        };
        let mut lost = None;
        test.leaders.retain(|leader| {
            let checked = self.tls.check(leader.certificates());
            let counts = checked.is_ok();
            lost = checked
                .err()
                .map(|refused| (leader.who().clone(), refused.error))
                .or(lost.take());
            counts
        });
        if let Some((who, why)) = lost.filter(|_| test.leaders.is_empty()) {
            test.abandon(format!(
                "its leader \"{}\" (serial {}) is refused from now on: \"{why}\"",
                who.name, who.serial
            ));
            test.stop_now();
        }
    }

    /// End test `number` when its lease does.
    async fn watch_lease(self, number: u64) {
        loop {
            let expires = {
                let mut node = self.lock();
                let Some(test) = node.unfinished(number) else {
                    return;
                };
                test.check_lease();
                if test.phase >= TestPhase::Draining || test.is_abandoned() {
                    return;
                }
                let Some(owner) = &test.owner else { return };
                owner.permit.expires()
            };
            tokio::time::sleep_until(expires.into()).await;
        }
    }

    /// Wait until a launched test is ready. Abandons it at the timeout.
    async fn await_ready(&self, launched: Launched) -> Result<(), StartError> {
        let Launched {
            number,
            ready,
            error,
        } = launched;
        match tokio::time::timeout(self.start_timeout, ready.recv_async()).await {
            Ok(Ok(())) => {
                if let Some(test) = self.lock().unfinished(number) {
                    test.phase = match test.gate {
                        Some(_) => TestPhase::Ready,
                        None => TestPhase::Running,
                    };
                }
                Ok(())
            }
            Ok(Err(_)) => Err(match error.recv_async().await {
                Ok(e) => e.into(),
                Err(_) => StartError::Failed("the test ended during startup".into()),
            }),
            Err(_) => {
                let reason = "test startup timed out";
                if let Some(test) = self.lock().unfinished(number) {
                    test.abandon(reason);
                }
                Err(StartError::Failed(reason.into()))
            }
        }
    }

    fn launch(
        &self,
        mut config: TestConfig,
        load: PlannedLoad,
        owner: Option<Owner>,
        by: &By,
    ) -> Result<Launched, StartError> {
        let (command_tx, command_rx) = flume::unbounded();
        let (ready_tx, ready_rx) = flume::bounded(1);
        let (error_tx, error_rx) = flume::bounded(1);
        let progress = Progress::default();
        let (gate_tx, gate_rx) = match &owner {
            Some(_) => {
                let (tx, rx) = flume::bounded(1);
                (Some(tx), Some(rx))
            }
            None => (None, None),
        };

        let permit = owner.as_ref().map(|o| o.permit.clone());
        let (number, shared_state, artifacts, insight) = {
            let mut node = self.lock();
            if let Some(test) = node.active_test() {
                return Err(StartError::Busy(test.describe()));
            }
            let stuck = node.stuck_threads(Duration::ZERO);
            if stuck > 0 {
                return Err(StartError::Blocked(format!(
                    "{stuck} threads of earlier tests do not stop, probably because of their \
                     plugins; restart the agent if this does not change"
                )));
            }
            // Override auto-detect with the core count computed at startup: CPU
            // isolation may since have restricted this process to one core.
            if config.cores == 0 {
                config.cores = node.cores;
            }
            capacity::check_plugin_limits(&config, &node.max_plugin_limits, node.cores)
                .map_err(StartError::Rejected)?;
            // Last, so that a refused test leaves nothing behind.
            let artifacts = self.policy.create_artifacts(&mut config)?;
            let insight = Insight::new(self.machine.clone(), &config, self.log.clone());
            let latest = node.test.as_mut().and_then(|test| test.thread.take());
            node.abandoned.extend(latest);
            node.abandoned.retain(LoadingThread::is_running);
            node.tests_started += 1;
            node.shared_state = SharedState::new();
            node.shared_state.set_node_id(node.id.0.clone());
            node.shared_state.set_test(&config);
            let this_use = Use::new(by, owner.as_ref().map(|owner| owner.test.clone()));
            let use_id = this_use.id.clone();
            let used_before = node.note_use(this_use);
            node.test = Some(Test {
                number: node.tests_started,
                owner,
                use_id,
                used_before,
                leaders: vec![by.leader.clone()],
                phase: TestPhase::Preparing,
                loading: true,
                thread: None,
                workers: config.cores,
                commands: command_tx,
                gate: gate_tx,
                last_seq: 0,
                progress: progress.clone(),
                insight: insight.clone(),
                abandoned_because: None,
                stopping: false,
                stopping_now: false,
                asked_to_stop: false,
                warnings: Vec::new(),
                outcome: None,
            });
            let shared_state = node.shared_state.clone();
            (node.tests_started, shared_state, artifacts, insight)
        };

        let load_timeout = config
            .plugin
            .as_ref()
            .map_or(Duration::ZERO, |plugin| plugin.limits.load_timeout);
        let agent = self.clone();
        let run = move || {
            let prepared = shared_state.clone();
            // Loading a plugin can take long. The engine sees to the test itself.
            netanvil_core::priority::be_ordinary();
            let (recorder, signals) = (std::rc::Rc::new(progress.recorder()), shared_state.clone());
            let onlooker = insight.onlooker(recorder.clone());
            let (reports, updates) = (onlooker.clone(), shared_state.clone());
            let draining = agent.clone();
            let mut hooks = Hooks::new()
                .on_layout(move |layout| insight.set_layout(layout))
                .on_window(move |window, measured| recorder.on_window(window, measured))
                .watch_workers(onlooker)
                .on_progress(move |update| {
                    updates.update_from_progress(update);
                    reports.on_progress(update);
                })
                .on_drain(move || {
                    if let Some(test) = draining.lock().unfinished(number) {
                        test.phase = TestPhase::Draining;
                    }
                })
                .commands(command_rx)
                .pushed_signals(move || signals.pushed_signals())
                .ready(ready_tx);
            if let Some(permit) = permit {
                hooks = hooks.send_permit(permit);
            }
            if let Some(gate) = gate_rx {
                hooks = hooks.start_gate(gate);
            }
            // False if the test was abandoned while it was loading.
            let begin_run = |ready: &PreparedTest| match agent.lock().unfinished(number) {
                Some(test) => {
                    prepared.set_target_changes(ready.target_changes());
                    test.loading = false;
                    test.thread = None;
                    test.warnings = ready.warnings().to_vec();
                    true
                }
                None => false,
            };
            let result = run_unless_abandoned(&agent.machine, config, load, hooks, begin_run);
            let Some(result) = result else { return };
            if let Ok(result) = &result {
                shared_state.complete(result);
            }
            // Before anybody knows that they can try again.
            drop(artifacts);
            if !agent.record_outcome(number, result, &error_tx) {
                return;
            }
            // Gone at once if the next test starts earlier.
            std::thread::sleep(METRICS_LINGER);
            shared_state.reset_metrics();
        };
        let spawned = std::thread::Builder::new()
            .name("netanvil-agent-test".into())
            .spawn(run);
        match spawned {
            Ok(thread) => {
                let mut node = self.lock();
                let test = node.test.as_mut();
                if let Some(test) = test.filter(|t| t.number == number && t.loading) {
                    test.thread = Some(LoadingThread::new(thread, load_timeout));
                }
            }
            Err(e) => {
                let error = format!("spawn test thread: {e}");
                if let Some(test) = self.lock().unfinished(number) {
                    test.finish(Outcome {
                        error: Some(error.clone()),
                        ..Default::default()
                    });
                }
                return Err(StartError::Failed(error));
            }
        }
        Ok(Launched {
            number,
            ready: ready_rx,
            error: error_rx,
        })
    }

    /// False if the test was ended while it was loading.
    fn record_outcome(
        &self,
        number: u64,
        result: netanvil_types::Result<TestResult>,
        error_tx: &flume::Sender<NetAnvilError>,
    ) -> bool {
        match &result {
            Ok(r) => tracing::info!(
                total_requests = r.total_requests,
                total_errors = r.total_errors,
                "test completed"
            ),
            Err(e) => tracing::error!("test failed: {}", printable(&why_failed(e))),
        }
        let (mut outcome, error) = match result {
            Ok(result) => (
                Outcome {
                    error: (result.stuck_threads > 0).then(|| {
                        format!(
                            "{} threads did not stop, so the result is incomplete",
                            result.stuck_threads
                        )
                    }),
                    result: Some(result),
                    ..Default::default()
                },
                None,
            ),
            Err(e) => (
                Outcome {
                    result: None,
                    error: Some(why_failed(&e)),
                    invalid: matches!(e, NetAnvilError::Config(_)),
                },
                Some(e),
            ),
        };
        let current = match self.lock().unfinished(number) {
            Some(test) => {
                test.loading = false;
                test.thread = None;
                if matches!(error, Some(NetAnvilError::StoppedEarly)) {
                    outcome.error = test.stopped_early();
                }
                if let Some(result) = &outcome.result {
                    test.warnings.clone_from(&result.warnings);
                }
                test.finish(outcome);
                true
            }
            None => false,
        };
        // Only now, so that a client told of a failure finds the node idle.
        if let Some(e) = error {
            let _ = error_tx.send(e);
        }
        current
    }
}

/// For the log, and for whoever asks for the result.
fn why_failed(error: &NetAnvilError) -> String {
    shortened_to(MAX_AGENT_ERROR_BYTES, error.to_string())
}

/// Abandons a test that was started by hand when its client goes away.
struct AbandonOnDrop<'a> {
    agent: &'a Agent,
    number: Option<u64>,
}

impl Drop for AbandonOnDrop<'_> {
    fn drop(&mut self) {
        let Some(number) = self.number else { return };
        if let Some(test) = self.agent.lock().unfinished(number) {
            test.abandon("the client that started the test went away");
        }
    }
}

/// Prepare and run a test. `begin_run` is asked in between; `None` means that it said no.
///
/// A panic becomes an error: an agent has to survive whatever a configuration
/// provokes and be ready for the next test.
fn run_unless_abandoned(
    machine: &Machine,
    config: TestConfig,
    load: PlannedLoad,
    hooks: Hooks,
    begin_run: impl FnOnce(&PreparedTest) -> bool,
) -> Option<netanvil_types::Result<TestResult>> {
    let run = || match netanvil_runner::prepare_on(machine, config, load) {
        Err(e) => Some(Err(e)),
        Ok(test) => begin_run(&test).then(|| {
            let _measurement = Measurement::begin();
            test.run(hooks)
        }),
    };
    // Unwind safety: the closure and its hooks share the node and the live
    // metrics with the server. Both are behind mutexes that are only held to
    // copy values in and out. Everything else is dropped by unwinding.
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown reason");
        Some(Err(NetAnvilError::Other(format!(
            "the test panicked: {message}"
        ))))
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::http::StatusCode;
    use netanvil_certs::testing;
    use netanvil_serve::{Kind, Port};
    use netanvil_types::RateConfig;

    #[test]
    fn a_panic_becomes_an_error() {
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            ..Default::default()
        };
        let run = |begin_run: fn(&PreparedTest) -> bool| {
            let hooks = Hooks::new();
            let load = config.planned_load();
            run_unless_abandoned(&Machine::this(), config.clone(), load, hooks, begin_run)
        };
        let error = run(|_| panic!("boom {}", 1)).unwrap().unwrap_err();
        assert!(error.to_string().contains("boom 1"), "{error}");

        assert!(run(|_| false).is_none());
    }

    fn agent() -> Agent {
        agent_with(testing::access(Kind::Agent).tls)
    }

    pub(crate) fn agent_with(tls: Arc<dyn ServerTls>) -> Agent {
        let start_timeout = Duration::from_secs(1);
        Agent::new(
            NodeId("a".into()),
            "127.0.0.1:1".into(),
            1,
            start_timeout,
            tls,
        )
    }

    fn by_somebody() -> By {
        By {
            leader: testing::machine().caller(Port::Agent, Kind::Leader, "leader1"),
            address: "127.0.0.1".parse().unwrap(),
        }
    }

    /// An agent, and somebody whose certificate is revoked since a moment ago.
    pub(crate) fn with_a_revoked_client() -> (Agent, By) {
        let machine = testing::Machine::new();
        let tls = machine.server(Kind::Agent);
        let agent = Agent {
            tls: tls.clone(),
            ..agent()
        };
        let leader = machine.caller(Port::Agent, Kind::Leader, "leader1");
        assert_eq!(agent.check_client(&leader), Ok(()));
        let ca = machine.dir().ca().unwrap();
        let revoked = [leader.who().serial.clone()];
        machine.dir().revoke(&ca, &revoked, machine.now()).unwrap();
        tls.refresh();
        let by = By {
            leader,
            ..by_somebody()
        };
        (agent, by)
    }

    /// It takes a while until a large test was read.
    #[tokio::test]
    async fn a_client_is_checked_again_when_its_test_starts() {
        let (agent, by) = with_a_revoked_client();
        let test = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            ..Default::default()
        };
        let Err(StartError::NotAllowed(refused)) = agent.start(test, &by).await else {
            panic!("it has started, or has failed for another reason");
        };
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert!(refused.error.contains("revoked"), "{}", refused.error);
        assert!(agent.lock().test.is_none());
    }

    /// Begin a test. No agent takes one as long as the threads of an earlier one in the same
    /// process are about to end, and others are tested beside this one.
    fn launch(agent: &Agent, config: TestConfig, by: &By) -> Launched {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let load = config.planned_load();
            match agent.launch(config.clone(), load, None, by) {
                Ok(test) => return test,
                Err(StartError::Blocked(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => panic!("not started"),
            }
        }
    }

    fn await_end(agent: &Agent) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while agent.lock().active_test().is_some() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// It refuses everybody then.
    #[test]
    fn an_agent_needs_a_restart_if_nobody_looks_at_its_certificates_any_more() {
        let machine = testing::Machine::new();
        let files = machine.server(Kind::Agent);
        let agent = agent_with(files.clone());
        assert!(!agent.needs_restart());
        // There is no such time, so whoever asks for it panics.
        machine.wait(Duration::MAX);
        let look = std::thread::spawn(move || files.refresh());
        look.join().unwrap_err();
        assert!(agent.needs_restart());
    }

    #[test]
    fn what_shows_at_the_end_of_a_test_is_reported_as_well() {
        let kernel = tempfile::tempdir().unwrap();
        let write = |file: &str, content: &str| {
            let path = kernel.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write("proc/self/cgroup", "0::/\n");
        write("sys/fs/cgroup/cpu.max", "100000 100000\n");
        write("sys/fs/cgroup/cpu.stat", "nr_periods 7\nnr_throttled 0\n");
        let mut agent = agent();
        agent.machine = Machine::at(kernel.path(), None);
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            duration: Duration::from_secs(60),
            rate: RateConfig::Static { rps: 0.0 },
            ..Default::default()
        };
        let test = launch(&agent, config, &by_somebody());
        let warnings = || agent.lock().test.as_ref().unwrap().warnings.clone();
        test.ready.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(warnings(), Vec::<String>::new());
        write("sys/fs/cgroup/cpu.stat", "nr_periods 17\nnr_throttled 5\n");
        agent.lock().unfinished(test.number).unwrap().stop();
        await_end(&agent);
        let warnings = warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("in 5 of 10 periods"), "{warnings:?}");
    }

    /// All of them are looked at again and again. Whoever shows another one each time must
    /// not keep the agent busy with that.
    #[test]
    fn a_leader_controls_a_test_with_each_certificate_once() {
        let agent = agent();
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            duration: Duration::from_secs(60),
            rate: RateConfig::Static { rps: 0.0 },
            ..Default::default()
        };
        let by = by_somebody();
        launch(&agent, config, &by);
        let shown = |leader: &Caller, with: usize| {
            let own = leader.certificates()[0].clone();
            let all = vec![own; 1 + with];
            Caller::at(Port::Agent, all.into()).unwrap()
        };
        let other = by_somebody().leader;
        let mut node = agent.lock();
        let test = node.test.as_mut().unwrap();
        for with in 1..10 {
            test.continue_for(&shown(&by.leader, with));
            test.continue_for(&shown(&other, with));
            // The last ones count, as those before can be from a CA that has ended.
            let known = test.leaders.iter().map(|l| l.certificates().len());
            assert_eq!(known.collect::<Vec<_>>(), [1 + with; 2]);
        }
        test.stop_now();
        drop(node);
        await_end(&agent);
    }

    /// The leader asks for it with every report, and it is kept until the next test.
    #[test]
    fn an_error_that_repeats_a_long_target_is_shortened() {
        let agent = agent();
        let config = TestConfig {
            targets: vec![format!("tcp://{}:1", "a".repeat(1 << 20))],
            ..Default::default()
        };
        launch(&agent, config, &by_somebody());
        await_end(&agent);
        let node = agent.lock();
        let outcome = node.test.as_ref().unwrap().outcome.as_ref().unwrap();
        let error = outcome.error.as_ref().unwrap();
        assert_eq!(error.len(), MAX_AGENT_ERROR_BYTES, "{error:.200}");
        assert!(outcome.invalid);
    }

    #[test]
    fn a_test_that_has_been_replaced_cannot_change_its_successor() {
        let agent = agent();
        // Rejected when it is prepared.
        let config = TestConfig {
            targets: vec!["udp://127.0.0.1".into()],
            ..Default::default()
        };
        assert_eq!(launch(&agent, config, &by_somebody()).number, 1);
        assert!(agent.lock().unfinished(2).is_none());
        let (error_tx, _error_rx) = flume::bounded(1);
        let stale = Err(NetAnvilError::Other("stale".into()));
        agent.record_outcome(7, stale, &error_tx);
        await_end(&agent);
        let node = agent.lock();
        let outcome = node.test.as_ref().unwrap().outcome.as_ref().unwrap();
        assert!(!outcome.error.as_ref().unwrap().contains("stale"));
        assert_eq!(node.state(), NodeState::Idle);
    }
}
