//! A runner for tests of what an agent does with its tests: the commands of a
//! leader, leases, stops and what is reported.
//!
//! Its tests send nothing. Each one is a task on the runtime of the test that
//! uses it, on the clock of tokio, which such a test pauses. It reports what a
//! load generator would measure that sends every request when it is due, to a
//! target that answers each one after the same time, or never.
//!
//! What a test of an agent then sees is exact: a request is due at a multiple of
//! the interval of its rate after the start, or after the last change of the
//! rate, and is counted in the window in which its answer arrives.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::future::Future;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_core::{AggregateMetrics, ProgressUpdate, SendPermit, TestResult, WorkerCommand};
use netanvil_metrics::{HdrMetricsCollector, LatencyBuckets};
use netanvil_runner::HookParts;
use netanvil_types::target::TargetChanges;
use netanvil_types::{
    ControllerInfo, ControllerType, ControllerView, ExecutionError, ExecutionResult, FailureKind,
    HoldCommand, MetricsCollector, MetricsSnapshot, NetAnvilError, PlannedLoad, RateConfig,
    SaturationInfo, TestConfig, TimingBreakdown,
};

use crate::clock::now;
use crate::runner::{panicked, Job, NodeSide, Started, TestRunner, METRICS_LINGER};

/// What the tests of a [`FakeRunner`] do.
#[derive(Debug, Clone)]
pub struct Script {
    /// How long a test takes to prepare. `None`: it never gets ready.
    pub prepares_for: Option<Duration>,
    /// What preparing ends with, in place of a test that is ready.
    pub fails_with: Option<Failure>,
    /// The test panics with this message when it begins to run.
    pub panics_with: Option<String>,
    /// Which changes of its targets the prepared test says it can take.
    pub target_changes: TargetChanges,
    /// Which limits of the machine the prepared test says matter for it.
    pub warnings: Vec<String>,
    /// No request can be generated: for each one that is due, the generator
    /// fails with this message, and nothing is sent.
    pub generator_fails_with: Option<String>,
    /// How long the target takes to answer a request. `None`: it never does,
    /// and every request ends with its timeout.
    pub answers_after: Option<Duration>,
    /// Of the requests that are sent, every one whose number is a multiple of
    /// this gets no answer, whatever the others get.
    pub unanswered_every: Option<u64>,
    /// How many requests per second the test can send. What is due beyond that
    /// is dropped, as by a timer thread whose workers do not keep up. `None`:
    /// any number.
    pub capacity: Option<f64>,
    /// The test goes on to its end, whoever tells it to stop.
    pub ignores_stop: bool,
}

impl Default for Script {
    /// A test that is ready at once and whose target answers after a millisecond.
    fn default() -> Self {
        Self {
            prepares_for: Some(Duration::ZERO),
            fails_with: None,
            panics_with: None,
            target_changes: TargetChanges::Taken,
            warnings: Vec::new(),
            generator_fails_with: None,
            answers_after: Some(Duration::from_millis(1)),
            unanswered_every: None,
            capacity: None,
            ignores_stop: false,
        }
    }
}

/// Why a test cannot be prepared.
#[derive(Debug, Clone)]
pub enum Failure {
    /// The configuration is at fault.
    Invalid(String),
    /// Something else is, such as a name that cannot be resolved.
    Other(String),
}

impl From<Failure> for NetAnvilError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Invalid(why) => Self::Config(why),
            Failure::Other(why) => Self::Other(why),
        }
    }
}

/// What a test of a [`FakeRunner`] was given and has done so far.
#[derive(Debug, Clone)]
pub struct Seen {
    /// The test as the agent passed it on.
    pub config: TestConfig,
    /// And what the agent said about its load.
    pub load: PlannedLoad,
    /// How far the test has come.
    pub stage: Stage,
    /// How many requests its target would have received, as of the last time
    /// that the test did something: the end of a control interval, a command, or
    /// the end of its load.
    pub sent: u64,
    /// The commands that have reached it, in their order.
    pub told: Vec<Told>,
}

/// How far a test of a [`FakeRunner`] has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// It is being prepared, or was ended while it was, or could not be.
    Preparing,
    /// It is prepared, and waits to be started if somebody has to do that.
    Ready,
    /// It sends requests.
    Sending,
    /// It waits for the answers to its last requests.
    Draining,
    /// It has ended and said how.
    Ended,
}

/// A command that has reached a test of a [`FakeRunner`].
#[derive(Debug, Clone, PartialEq)]
pub enum Told {
    /// Send at this rate.
    Rate(f64),
    /// Send at the rate of the configuration again.
    Release,
    /// Send to these targets.
    Targets(Vec<String>),
    /// Send these headers.
    Headers(Vec<(String, String)>),
    /// Stop sending.
    Stop,
    /// The same, because the load has come to its end.
    EndLoad,
    /// Do not wait for answers either.
    StopNow,
}

/// A [`TestRunner`] whose tests do what a [`Script`] says, and send nothing.
pub struct FakeRunner {
    script: Mutex<Script>,
    seen: Arc<Mutex<Vec<Seen>>>,
    accepted: flume::Sender<Play>,
}

impl FakeRunner {
    /// A runner whose tests follow `script`, and what plays them: a future that
    /// has to run in the `LocalSet` of the test for as long as the runner is
    /// used, because the connections of a test to its agent are not `Send`.
    pub fn new(script: Script) -> (Arc<Self>, impl Future<Output = ()>) {
        let (accepted, plays) = flume::unbounded::<Play>();
        let runner = Arc::new(Self {
            script: Mutex::new(script),
            seen: Arc::default(),
            accepted,
        });
        let playing = async move {
            while let Ok(play) = plays.recv_async().await {
                tokio::task::spawn_local(play.run());
            }
        };
        (runner, playing)
    }

    /// Change what the tests do that start from now on.
    pub fn script(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.script.lock().unwrap());
    }

    /// Every test that an agent has passed to this runner, the first one first.
    pub fn tests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The latest of [`tests`](Self::tests).
    ///
    /// # Panics
    ///
    /// If there is none.
    pub fn latest(&self) -> Seen {
        let seen = self.seen.lock().unwrap();
        seen.last().expect("no test has reached the runner").clone()
    }
}

impl TestRunner for FakeRunner {
    fn start(&self, job: Job) -> std::io::Result<Started> {
        let script = self.script.lock().unwrap().clone();
        let mut seen = self.seen.lock().unwrap();
        let record = Record {
            seen: self.seen.clone(),
            index: seen.len(),
        };
        seen.push(Seen {
            config: job.config.clone(),
            load: job.load,
            stage: Stage::Preparing,
            sent: 0,
            told: Vec::new(),
        });
        let play = Play {
            job,
            script,
            record,
        };
        let nobody = |_| std::io::Error::other("nothing plays the tests of this runner");
        self.accepted.send(play).map_err(nobody)?;
        Ok(Started { thread: None })
    }
}

/// Where a test notes what [`FakeRunner::tests`] returns about it.
struct Record {
    seen: Arc<Mutex<Vec<Seen>>>,
    index: usize,
}

impl Record {
    fn note(&self, change: impl FnOnce(&mut Seen)) {
        change(&mut self.seen.lock().unwrap()[self.index]);
    }
}

/// A test that the agent has passed on, on its way to the task that plays it.
struct Play {
    job: Job,
    script: Script,
    record: Record,
}

impl Play {
    /// What the thread of a real test does, from the preparation to the time
    /// after the end in which its metrics can still be read.
    async fn run(self) {
        let Play {
            job,
            script,
            record,
        } = self;
        let record = Rc::new(record);
        let Job {
            config, mut node, ..
        } = job;
        let hooks = node.hooks().into_parts();
        let node = Rc::new(node);
        let test = Test {
            config,
            script,
            record: record.clone(),
        };
        // A task of its own, so that a panic ends this test and nothing else, as
        // it would on its thread.
        let played = tokio::task::spawn_local(test.play(node.clone(), hooks)).await;
        let result = match played {
            Ok(None) => return,
            Ok(Some(result)) => result,
            Err(failed) if failed.is_panic() => Err(panicked(failed.into_panic())),
            // The runtime is ending.
            Err(_) => return,
        };
        let Ok(node) = Rc::try_unwrap(node) else {
            return;
        };
        record.note(|seen| seen.stage = Stage::Ended);
        let Some(shown) = node.finish(result) else {
            return;
        };
        tokio::time::sleep(METRICS_LINGER).await;
        shown.forget();
    }
}

/// One test that is played.
struct Test {
    config: TestConfig,
    script: Script,
    record: Rc<Record>,
}

/// How a test was told to end.
enum End {
    /// It waits for its answers.
    Stop,
    /// It does not.
    Now,
}

/// The rate of the configuration, and the one that somebody holds it at.
struct Rate {
    configured: f64,
    held: Option<f64>,
}

impl Rate {
    fn now(&self) -> f64 {
        self.held.unwrap_or(self.configured)
    }

    fn view(&self) -> ControllerView {
        ControllerView {
            info: ControllerInfo {
                controller_type: ControllerType::Static,
                current_rps: self.now(),
                editable_actions: Vec::new(),
                params: serde_json::Value::Null,
            },
            held: self.held.is_some(),
            held_rps: self.held,
            // A script does not remember what a hold at 0 has replaced.
            before_pause: None,
        }
    }
}

/// The next command, or never if nobody can send one any more.
async fn next(commands: &Option<flume::Receiver<WorkerCommand>>) -> WorkerCommand {
    let received = match commands {
        Some(commands) => commands.recv_async().await.ok(),
        None => None,
    };
    match received {
        Some(command) => command,
        None => std::future::pending().await,
    }
}

impl Test {
    /// `None` if the agent has ended the test while it was being prepared.
    async fn play(
        mut self,
        node: Rc<NodeSide>,
        hooks: HookParts,
    ) -> Option<netanvil_types::Result<TestResult>> {
        match self.script.prepares_for {
            Some(time) => tokio::time::sleep(time).await,
            None => std::future::pending().await,
        }
        if let Some(failure) = self.script.fails_with.take() {
            return Some(Err(failure.into()));
        }
        if !node.begin(self.script.target_changes.clone(), &self.script.warnings) {
            return None;
        }
        drop(node);
        if let Some(message) = &self.script.panics_with {
            panic!("{message}");
        }
        Some(self.run(hooks).await)
    }

    /// Note a command, and carry out what does not depend on the time. Returns
    /// how the test has to end if the command says so.
    fn take(&self, command: WorkerCommand, rate: &mut Rate) -> Option<End> {
        let told = match command {
            WorkerCommand::Hold(HoldCommand::Hold(rps)) => {
                rate.held = Some(rps);
                Told::Rate(rps)
            }
            WorkerCommand::Hold(HoldCommand::Release) => {
                rate.held = None;
                Told::Release
            }
            WorkerCommand::UpdateTargets(targets) => Told::Targets(targets.into_names()),
            WorkerCommand::UpdateMetadata(headers) => Told::Headers(headers),
            WorkerCommand::ControllerInfo { response_tx }
            | WorkerCommand::ControllerInBrief { response_tx } => {
                let _ = response_tx.send(rate.view());
                return None;
            }
            WorkerCommand::ControllerUpdate { response_tx, .. } => {
                let _ = response_tx.send(Err("this test has no rate controller".into()));
                return None;
            }
            WorkerCommand::Stop => Told::Stop,
            WorkerCommand::EndLoad => Told::EndLoad,
            WorkerCommand::StopNow => Told::StopNow,
        };
        let end = match told {
            Told::Stop | Told::EndLoad => Some(End::Stop),
            Told::StopNow => Some(End::Now),
            _ => None,
        };
        self.record.note(|seen| seen.told.push(told));
        end.filter(|_| !self.script.ignores_stop)
    }

    async fn run(self, hooks: HookParts) -> netanvil_types::Result<TestResult> {
        let HookParts {
            mut on_progress,
            commands,
            mut pushed_signals,
            ready,
            start_gate,
            send_permit,
            mut on_window,
            on_drain,
            // A scripted test has neither a limit of requests in flight, nor threads
            // or workers to show, nor requests to record.
            keep_in_flight_limit: _,
            on_layout: _,
            workers_observer: _,
            event_recorder: _,
        } = hooks;
        let mut rate = Rate {
            configured: match self.config.rate {
                RateConfig::Static { rps } => rps,
                // What such a test would send is up to whoever holds its rate.
                _ => 0.0,
            },
            held: None,
        };
        self.record.note(|seen| seen.stage = Stage::Ready);
        if let Some(ready) = ready {
            let _ = ready.send(());
        }
        if let Some(gate) = start_gate {
            loop {
                tokio::select! {
                    // A rate that comes with the start is there before it.
                    biased;
                    command = next(&commands) => {
                        if self.take(command, &mut rate).is_some() {
                            return Err(NetAnvilError::StoppedEarly);
                        }
                    }
                    go = gate.recv_async() => match go {
                        Ok(_) => break,
                        Err(_) => {
                            let why = "the test was cancelled before it started";
                            return Err(NetAnvilError::Engine(why.into()));
                        }
                    },
                }
            }
        }

        let start = now();
        let interval = self.config.control_interval;
        let end = start + self.config.duration;
        let mut model = Model::new(&self.config, &self.script, start, send_permit);
        model.change_rate(rate.now(), start);
        let mut next_tick = start + interval;
        let mut stop_now = false;
        self.record.note(|seen| seen.stage = Stage::Sending);
        loop {
            tokio::select! {
                biased;
                command = next(&commands) => {
                    let at = now();
                    model.advance(at);
                    match self.take(command, &mut rate) {
                        Some(End::Stop) => break,
                        Some(End::Now) => {
                            stop_now = true;
                            break;
                        }
                        None => model.change_rate(rate.now(), at),
                    }
                }
                () = tokio::time::sleep_until(next_tick.min(end).into()) => {
                    // The end comes before a tick at the same time: the result has
                    // what the last window would have had.
                    if next_tick >= end {
                        model.advance(end);
                        break;
                    }
                    let (window, saturation) = model.tick(next_tick);
                    if let Some(pushed_signals) = &mut pushed_signals {
                        // Nothing here controls a rate with them.
                        drop(pushed_signals());
                    }
                    if let Some(on_window) = &mut on_window {
                        on_window(&window, &model.total);
                    }
                    if let Some(on_progress) = &mut on_progress {
                        let elapsed = next_tick - start;
                        on_progress(&ProgressUpdate {
                            elapsed,
                            measured: elapsed.saturating_sub(model.measure_from - start),
                            remaining: self.config.duration.saturating_sub(elapsed),
                            current_rps: window.total_requests() as f64 / interval.as_secs_f64(),
                            target_rps: rate.now(),
                            counts: model.total.counts(),
                            window: window.to_summary(),
                            latencies: LatencyBuckets::of(model.total.histogram()),
                            first_errors: model.total.first_errors().at(|at| {
                                at.saturating_duration_since(start).as_secs_f64()
                            }),
                            backpressure_drops: model.backpressure_drops,
                            saturation,
                            packets: model.total.packet_counters(),
                            // A test of the fake has no controller.
                            controller_state: Vec::new(),
                        });
                    }
                    next_tick += interval;
                }
            }
            self.record.note(|seen| seen.sent = model.sent);
        }

        let stopped = now();
        self.record.note(|seen| {
            seen.sent = model.sent;
            seen.stage = Stage::Draining;
        });
        for on_drain in on_drain {
            on_drain();
        }
        // Until the last answer, but not for longer than the test may wait.
        let patience = stopped + self.config.effective_drain_timeout();
        let last_outcome = model.in_flight.iter().map(|request| request.0.done).max();
        let drained = last_outcome.map_or(stopped, |last| last.min(patience));
        while !stop_now {
            tokio::select! {
                biased;
                command = next(&commands) => {
                    stop_now = matches!(self.take(command, &mut rate), Some(End::Now));
                }
                () = tokio::time::sleep_until(drained.into()) => break,
            }
        }
        model.finish(now(), stopped, &self.config, &self.script)
    }
}

/// A request that was sent and has no outcome yet. In the order of the outcomes.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct InFlight {
    /// When it is answered or times out.
    done: Instant,
    /// The first one that was sent has the number 1.
    number: u64,
    due: Instant,
    answered: bool,
}

/// What was measured in a window, of the requests of the warmup or of the others.
struct Window {
    collector: HdrMetricsCollector,
    in_flight_drops: u64,
    backpressure_drops: u64,
    generator_errors: u64,
    /// When the first of them was due.
    first_generator_error: Option<Instant>,
}

impl Window {
    fn new() -> Self {
        let mut collector = HdrMetricsCollector::new(0, Vec::new(), false);
        collector.set_clock(now);
        Self {
            collector,
            in_flight_drops: 0,
            backpressure_drops: 0,
            generator_errors: 0,
            first_generator_error: None,
        }
    }

    /// The request that was due then could not be generated.
    fn not_generated(&mut self, due: Instant) {
        self.generator_errors += 1;
        self.first_generator_error.get_or_insert(due);
    }

    /// End the window: what was measured in it, and how many requests were
    /// dropped for want of capacity. `generator_said` is the message of the
    /// requests that could not be generated.
    fn close(&mut self, generator_said: Option<&str>) -> (MetricsSnapshot, u64) {
        let mut snapshot = self.collector.snapshot();
        snapshot.counts.in_flight_drops = std::mem::take(&mut self.in_flight_drops);
        snapshot.counts.generator_errors = std::mem::take(&mut self.generator_errors);
        if let (Some(at), Some(said)) = (self.first_generator_error.take(), generator_said) {
            let kind = FailureKind::GeneratorError;
            snapshot.first_errors.add(kind, at, said);
        }
        (snapshot, std::mem::take(&mut self.backpressure_drops))
    }
}

/// The requests of a test: when they are due, which are sent, and when each one
/// has its outcome.
struct Model {
    measure_from: Instant,
    /// Whether requests are still due.
    sending: bool,
    rate: f64,
    /// The requests since the last change of the rate are due at multiples of
    /// its interval after this time.
    base: Instant,
    due_since_base: u64,
    last_due: Option<Instant>,
    last_taken: Option<Instant>,
    /// The time that the test needs between two requests, if it cannot send any
    /// number of them.
    least_gap: Option<Duration>,
    permit: Option<SendPermit>,
    /// How many requests the permit allowed when the test last heard from its
    /// agent.
    allowed: Option<u64>,
    /// How many of them were sent.
    counted: u64,
    in_flight_limit: Option<usize>,
    generator_fails_with: Option<String>,
    timeout: Duration,
    answers_after: Option<Duration>,
    unanswered_every: Option<u64>,
    in_flight: BinaryHeap<Reverse<InFlight>>,
    sent: u64,
    warmup: Window,
    measured: Window,
    /// Everything since the end of the warmup, up to the last tick.
    total: AggregateMetrics,
    /// The same for the requests that were dropped for want of capacity.
    backpressure_drops: u64,
}

impl Model {
    fn new(
        config: &TestConfig,
        script: &Script,
        start: Instant,
        permit: Option<SendPermit>,
    ) -> Self {
        let timeout = config.request_timeout();
        let cores = config.cores.max(1);
        let per_core = config.max_in_flight.resolve(None, timeout, cores);
        Self {
            measure_from: start + config.warmup.unwrap_or_default(),
            sending: true,
            rate: 0.0,
            base: start,
            due_since_base: 0,
            last_due: None,
            last_taken: None,
            least_gap: script.capacity.and_then(interval_of),
            allowed: permit.as_ref().and_then(SendPermit::allowed_requests),
            permit,
            counted: 0,
            in_flight_limit: per_core.map(|limit| limit.saturating_mul(cores)),
            generator_fails_with: script.generator_fails_with.clone(),
            timeout,
            answers_after: script.answers_after,
            unanswered_every: script.unanswered_every,
            in_flight: BinaryHeap::new(),
            sent: 0,
            warmup: Window::new(),
            measured: Window::new(),
            total: AggregateMetrics::new(),
            backpressure_drops: 0,
        }
    }

    /// From `at` on, which is now. What the permit allows changes with the
    /// commands of the leader, so this is also when the test hears of it.
    fn change_rate(&mut self, rate: f64, at: Instant) {
        self.allowed = self.permit.as_ref().and_then(SendPermit::allowed_requests);
        if rate == self.rate && self.due_since_base > 0 {
            return;
        }
        // The next request is not due earlier than the new rate has it follow
        // the last one.
        let after_last = self
            .last_due
            .and_then(|last| Some(last + interval_of(rate)?));
        self.base = after_last.map_or(at, |next| next.max(at));
        self.rate = rate;
        self.due_since_base = 0;
    }

    fn next_due(&self) -> Option<Instant> {
        if !self.sending || self.rate <= 0.0 {
            return None;
        }
        let since_base = self.due_since_base as f64 / self.rate;
        Some(self.base + Duration::from_secs_f64(since_base))
    }

    /// Everything that happens before `until`: the requests that are due before,
    /// and the outcomes that arrive by then.
    fn advance(&mut self, until: Instant) {
        loop {
            let due = self.next_due().filter(|due| *due < until);
            let done = self.in_flight.peek().map(|first| first.0.done);
            let done = done.filter(|done| *done <= until);
            match (due, done) {
                (None, None) => break,
                (Some(due), done) if done.is_none_or(|done| due < done) => self.request(due),
                _ => self.complete(),
            }
        }
    }

    fn window(&mut self, due: Instant) -> &mut Window {
        match due >= self.measure_from {
            true => &mut self.measured,
            false => &mut self.warmup,
        }
    }

    /// A request is due.
    fn request(&mut self, due: Instant) {
        self.due_since_base += 1;
        self.last_due = Some(due);
        if let Some(least) = self.least_gap {
            if self.last_taken.is_some_and(|last| due < last + least) {
                self.window(due).backpressure_drops += 1;
                return;
            }
            self.last_taken = Some(due);
        }
        let counts = due >= self.measure_from;
        let expired = self.permit.as_ref().is_some_and(|p| due >= p.expires());
        let used_up = counts && self.allowed.is_some_and(|allowed| self.counted >= allowed);
        if expired || used_up {
            return;
        }
        if self
            .in_flight_limit
            .is_some_and(|limit| self.in_flight.len() >= limit)
        {
            self.window(due).in_flight_drops += 1;
            return;
        }
        // As for a worker, whose generator is asked when the request has a place
        // among those that are outstanding.
        if self.generator_fails_with.is_some() {
            self.window(due).not_generated(due);
            return;
        }
        self.counted += u64::from(counts);
        self.sent += 1;
        let number = self.sent;
        let ignored = self
            .unanswered_every
            .is_some_and(|n| number.is_multiple_of(n));
        let answer = self
            .answers_after
            .filter(|after| !ignored && *after <= self.timeout);
        self.in_flight.push(Reverse(InFlight {
            done: due + answer.unwrap_or(self.timeout),
            number,
            due,
            answered: answer.is_some(),
        }));
    }

    /// The request whose outcome comes first has it.
    fn complete(&mut self) {
        let Some(Reverse(request)) = self.in_flight.pop() else {
            return;
        };
        let InFlight {
            done,
            number,
            due,
            answered,
        } = request;
        let received = if answered { 200 } else { 0 };
        self.window(due).collector.record(&ExecutionResult {
            request_id: number,
            intended_time: due,
            sent_time: due,
            actual_time: due,
            dispatch_time: due,
            timing: TimingBreakdown {
                total: done - due,
                ..Default::default()
            },
            status: answered.then_some(200),
            bytes_sent: 100,
            bytes_received: received,
            response_size: received,
            error: (!answered).then_some(ExecutionError::Timeout),
            response_headers: None,
            response_body: None,
        });
    }

    /// Close the window that ends at `at`. Returns what was measured in it, the
    /// warmup included.
    fn tick(&mut self, at: Instant) -> (AggregateMetrics, SaturationInfo) {
        self.advance(at);
        let mut window = AggregateMetrics::new();
        let mut saturation = SaturationInfo {
            in_flight_count: self.in_flight.len() as u64,
            in_flight_capacity: self.in_flight_limit.unwrap_or(0) as u64,
            ..Default::default()
        };
        let said = self.generator_fails_with.as_deref();
        let (warmup, measured) = (self.warmup.close(said), self.measured.close(said));
        for (snapshot, backpressure_drops) in [&warmup, &measured] {
            saturation.in_flight_drops += snapshot.counts.in_flight_drops;
            saturation.backpressure_drops += backpressure_drops;
            window.merge(snapshot);
        }
        self.total.merge(&measured.0);
        self.backpressure_drops += measured.1;
        (window, saturation)
    }

    /// The result of a test that stopped sending at `stopped` and ends now, at
    /// `at`. Whatever has no outcome by now is abandoned.
    fn finish(
        mut self,
        at: Instant,
        stopped: Instant,
        config: &TestConfig,
        script: &Script,
    ) -> netanvil_types::Result<TestResult> {
        self.sending = false;
        self.advance(at);
        let said = self.generator_fails_with.as_deref();
        let (snapshot, backpressure_drops) = self.measured.close(said);
        self.total.merge(&snapshot);
        self.backpressure_drops += backpressure_drops;
        self.total.add_abandoned(self.in_flight.len() as u64);
        let measured = stopped.saturating_duration_since(self.measure_from);
        let saturation = SaturationInfo {
            backpressure_drops: self.backpressure_drops,
            ..Default::default()
        };
        let workers = config.cores.max(1);
        let mut result = TestResult::new(&self.total, measured, workers, saturation, 0, None);
        result.warnings.clone_from(&script.warnings);
        // What the engine makes of a test whose target was never involved.
        let nothing_else = result.total_requests == 0 && self.backpressure_drops == 0;
        if result.generator_errors > 0 && nothing_else {
            return Err(NetAnvilError::Engine(format!(
                "no request was sent: the generator failed all {} times",
                result.generator_errors
            )));
        }
        Ok(result)
    }
}

/// The time between two requests at this rate, if any are due at all.
fn interval_of(rate: f64) -> Option<Duration> {
    (rate > 0.0).then(|| Duration::from_secs_f64(1.0 / rate))
}
