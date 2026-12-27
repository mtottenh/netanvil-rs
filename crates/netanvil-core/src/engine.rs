//! Sets up and runs a load test: plans the thread layout, starts the worker
//! and timer threads, and hands over to the [`Coordinator`].

use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use compio::driver::ProactorBuilder;
use compio::runtime::{Runtime, RuntimeBuilder};
use netanvil_clock::owned;
use netanvil_clock::thread::{self, JoinHandle, Outcome};
use netanvil_metrics::{
    AggregateMetrics, CpuAffinityCounters, HdrMetricsCollector, HealthCounters, TcpHealthCounters,
};
use netanvil_topology::{pin_current_thread, CpuId};
use netanvil_types::{
    ConstraintConfig, EventRecorder, GainsConfig, MetricsSnapshot, NetAnvilError,
    NoopEventRecorder, Placement, PluginLimits, RateConfig, RequestExecutor, RequestScheduler,
    Result, SchedulerConfig, TestConfig,
};

use crate::breaks::{self, Breaks};
use crate::clock::Clock;
use crate::command::{ScheduledRequest, WorkerCommand, WorkerControl};
use crate::coordinator::{Coordinator, ProgressUpdate, LIMIT_CHECK_INTERVAL};
use crate::handle::{IoWorkerHandle, ThreadEvent, ThreadExit};
use crate::in_flight::InFlightLimit;
use crate::io_worker::{io_worker_loop, panic_message, Counting, IoWorkerConfig, WorkerMetrics};
use crate::isolation::AffinityGuard;
use crate::limits::Limits;
use crate::placement::{self, CoreLayout, CpuClaim};
use crate::priority;
use crate::result::TestResult;
use crate::scheduler::{ConstantRateScheduler, PoissonScheduler};
use crate::signal::{make_signal_source, HttpSignalPoller};
use crate::timer_thread::{
    timer_task, SendPermit, TimerStats, TimerThreadHandle, WorkerLink, FIRE_CHANNEL_CAPACITY,
};

/// How long workers may take to build their request pipelines.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Time between the moment all threads are ready and the start of the
/// schedule. Leaves room to start the timer thread.
const START_LEAD: Duration = Duration::from_millis(5);

/// Told which CPUs the threads of a test get.
pub type LayoutCallback = Box<dyn FnOnce(&CoreLayout)>;

/// Creates the event recorders of a test with this many I/O workers.
pub type OpenEventRecorders =
    Box<dyn FnOnce(usize) -> Result<(crate::EventRecorderFactory, KeepEventRecords)>>;

/// Called when the test starts, to keep what [`OpenEventRecorders`] has created.
/// A test that ends before that drops it, which has to remove it again.
pub type KeepEventRecords = Box<dyn FnOnce()>;

/// Optional connections between a test run and its surroundings.
#[derive(Default)]
pub struct TestOptions {
    /// Invoked each coordinator tick, on the thread that runs the test.
    pub on_progress: Option<crate::ProgressCallback>,
    /// Commands for mid-test control (HTTP API, distributed leader).
    pub external_commands: Option<flume::Receiver<WorkerCommand>>,
    /// Leave the automatic limit of requests in flight as it is without commands. It
    /// follows from the highest rate of the configuration, so a higher one that is
    /// held by hand can reach it.
    pub keep_in_flight_limit: bool,
    /// Push-based signals, read each coordinator tick. They override polled
    /// signals (from config) with the same key.
    pub pushed_signal_source: Option<crate::SignalSourceFn>,
    /// Creates a per-request event recorder for each I/O worker.
    pub event_recorder_factory: Option<crate::EventRecorderFactory>,
    /// Makes that factory once the number of workers is known, and before any
    /// is started. Used instead of the one above.
    pub open_event_recorders: Option<OpenEventRecorders>,
    /// Notified once all threads are ready. If nobody listens any more by then,
    /// the test is not started.
    pub ready_tx: Option<flume::Sender<()>>,
    /// If set, the ready test waits for a message before it generates load.
    /// Closing the channel cancels the test.
    pub start_gate: Option<flume::Receiver<Placement>>,
    /// If set, no more requests are sent than it allows. The test goes on when
    /// they are used up.
    pub send_permit: Option<SendPermit>,
    /// Invoked each coordinator tick before `on_progress`, with everything
    /// measured since the previous tick, warmup included, and everything
    /// measured since the end of the warmup.
    pub on_window: Option<crate::WindowCallback>,
    /// Invoked when no more requests are sent and the wait for outstanding
    /// ones begins.
    pub on_drain: Option<Box<dyn FnOnce()>>,
    /// Invoked before the threads are started.
    pub on_layout: Option<LayoutCallback>,
    /// Told what each worker does. Invoked each coordinator tick between
    /// `on_window` and `on_progress`.
    pub workers_observer: Option<Box<dyn crate::WorkersObserver>>,
}

/// Builder for configuring and running a load test with any protocol.
///
/// The engine knows nothing about protocols, so the executor, generator and
/// transformer factories are all required. `netanvil-runner` chooses them from
/// a `TestConfig`; use this builder directly to supply custom components.
///
/// Each factory is called once per I/O worker, on that worker's thread, to
/// create a core-local instance (the shared-nothing, thread-per-core design).
///
/// # Example
///
/// ```ignore
/// use netanvil_core::GenericTestBuilder;
///
/// let result = GenericTestBuilder::new(config, executor, generators, transformers)
///     .run()
///     .unwrap();
/// ```
pub struct GenericTestBuilder<E, F>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    config: TestConfig,
    executor_factory: F,
    generator_factory: crate::GenericGeneratorFactory<E::Spec>,
    transformer_factory: crate::GenericTransformerFactory<E::Spec>,
    options: TestOptions,
}

impl<E, F> GenericTestBuilder<E, F>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    /// Create a new test builder.
    ///
    /// The executor factory receives `Some` counters when
    /// the `health_sample_rate` of the test is above 0, `None` otherwise. The executor should
    /// pass these counters to its connection health observation layer.
    pub fn new(
        config: TestConfig,
        executor_factory: F,
        generator_factory: crate::GenericGeneratorFactory<E::Spec>,
        transformer_factory: crate::GenericTransformerFactory<E::Spec>,
    ) -> Self {
        Self {
            config,
            executor_factory,
            generator_factory,
            transformer_factory,
            options: TestOptions::default(),
        }
    }

    /// Replace the generator factory.
    pub fn generator_factory(mut self, factory: crate::GenericGeneratorFactory<E::Spec>) -> Self {
        self.generator_factory = factory;
        self
    }

    /// Replace all options at once.
    pub fn options(mut self, options: TestOptions) -> Self {
        self.options = options;
        self
    }

    /// Set a progress callback invoked each coordinator tick.
    pub fn on_progress(mut self, callback: impl FnMut(&ProgressUpdate) + 'static) -> Self {
        self.options.on_progress = Some(Box::new(callback));
        self
    }

    /// Set an external command channel for mid-test control (HTTP API, etc.).
    pub fn external_commands(mut self, rx: flume::Receiver<WorkerCommand>) -> Self {
        self.options.external_commands = Some(rx);
        self
    }

    /// See [`TestOptions::keep_in_flight_limit`].
    pub fn keep_in_flight_limit(mut self) -> Self {
        self.options.keep_in_flight_limit = true;
        self
    }

    /// Set a push-based signal source. Read each coordinator tick.
    /// Pushed signals override polled signals (from config) with the same key.
    /// Typically wired to `SharedState::pushed_signals()` for `PUT /signal`.
    pub fn pushed_signal_source(mut self, f: impl FnMut() -> Vec<(String, f64)> + 'static) -> Self {
        self.options.pushed_signal_source = Some(Box::new(f));
        self
    }

    /// Set a per-request event recorder factory. Called once per I/O worker core.
    pub fn event_recorder_factory(mut self, factory: crate::EventRecorderFactory) -> Self {
        self.options.event_recorder_factory = Some(factory);
        self
    }

    /// Like [`event_recorder_factory`](Self::event_recorder_factory), for
    /// recorders whose outputs are created together. An error ends the test
    /// before any thread is started.
    pub fn open_event_recorders(mut self, open: OpenEventRecorders) -> Self {
        self.options.open_event_recorders = Some(open);
        self
    }

    /// Set a readiness signal. Fired once all threads are ready. If the receiver
    /// is gone by then, the test fails instead of sending unsupervised load.
    pub fn ready_signal(mut self, tx: flume::Sender<()>) -> Self {
        self.options.ready_tx = Some(tx);
        self
    }

    /// Make the ready test wait for a message before it generates load.
    pub fn start_gate(mut self, rx: flume::Receiver<Placement>) -> Self {
        self.options.start_gate = Some(rx);
        self
    }

    /// Send requests only as long as this permits it.
    pub fn send_permit(mut self, permit: SendPermit) -> Self {
        self.options.send_permit = Some(permit);
        self
    }

    /// Set a callback that receives the measurements of each coordinator tick
    /// and those since the end of the warmup.
    pub fn on_window(
        mut self,
        callback: impl FnMut(&AggregateMetrics, &AggregateMetrics) + 'static,
    ) -> Self {
        self.options.on_window = Some(Box::new(callback));
        self
    }

    /// Set a callback for the moment when no more requests are sent.
    pub fn on_drain(mut self, callback: impl FnOnce() + 'static) -> Self {
        self.options.on_drain = Some(Box::new(callback));
        self
    }

    /// Set a callback for the CPUs that the threads get.
    pub fn on_layout(mut self, callback: impl FnOnce(&CoreLayout) + 'static) -> Self {
        self.options.on_layout = Some(Box::new(callback));
        self
    }

    /// Set an observer that is told what each worker does.
    pub fn watch_workers(mut self, observer: Box<dyn crate::WorkersObserver>) -> Self {
        self.options.workers_observer = Some(observer);
        self
    }

    /// Build and run the test. Blocks until completion.
    ///
    /// Fails if the configuration is unusable, if the threads do not get ready
    /// or are told to stop before that, or if a worker or the timer thread
    /// fails while the test is running.
    pub fn run(self) -> Result<TestResult> {
        let TestOptions {
            on_progress,
            external_commands,
            keep_in_flight_limit,
            pushed_signal_source,
            event_recorder_factory,
            open_event_recorders,
            ready_tx,
            start_gate,
            send_permit,
            on_window,
            on_drain,
            on_layout,
            workers_observer,
        } = self.options;
        let config = self.config;
        // The coordinator starts threads and waits for them. Among the tasks of
        // a simulation, only its thread can do that.
        assert!(
            !netanvil_clock::is_simulated_task(),
            "a test cannot be run by a task of a simulation (in `Sim::block_on`, `sim::run`, \
             or a thread that was started on a simulated clock): its coordinator has to be \
             the thread of the simulation. Run it in the test itself after `Sim::start()`, \
             and schedule what happens meanwhile with `Sim::at`"
        );
        // Declared early, to be removed last if the test does not start.
        let new_trace;
        let keep_event_records;
        let rate_can_be_overridden = external_commands.is_some() && !keep_in_flight_limit;
        let plan = Plan::new(&config, rate_can_be_overridden)?;
        if let Some(callback) = on_layout {
            callback(plan.layout());
        }

        // The controller comes first: if it cannot be built, no thread has to
        // be cleaned up. Its clock stands still until the schedule starts.
        let clock = Arc::new(ScheduleClock::new());
        new_trace = crate::TraceFile::open(&config.rate, config.control_trace.as_deref());
        let rate_controller = crate::build_rate_controller(
            &config.rate,
            &crate::ControlTiming {
                control_interval: plan.control_interval,
                metrics_delay: Duration::ZERO,
                request_timeout: config.request_timeout(),
                test_duration: config.duration,
            },
            clock.epoch,
            clock.clone(),
            config.control_trace.as_deref(),
        )?;
        let signals = config.external_metrics.as_ref();
        if signals.is_some() {
            // Before any thread is started.
            crate::signal::needs_the_real_clock();
        }
        let signals = signals.map(HttpSignalPoller::new).transpose()?;

        // Before the pinning: this may start a thread for writing.
        let event_recorder_factory = match open_event_recorders {
            Some(open) => {
                let (factory, keep) = open(plan.num_workers())?;
                keep_event_records = Some(keep);
                Some(factory)
            }
            None => {
                keep_event_records = None;
                event_recorder_factory
            }
        };

        // The coordinator runs on this thread. Pin it before spawning anything,
        // so that threads started by libraries stay off the hot cores.
        // On a simulated clock the threads of the test are tasks of this one,
        // and nothing of the machine is theirs: no CPU, no priority, no limit.
        let simulated = netanvil_clock::is_simulated();
        let _responsive = (!simulated).then(priority::stay_responsive);
        let _restore_affinity = (!simulated).then(AffinityGuard::save);
        if let Some(cpu) = plan.layout().coordinator {
            if let Err(e) = pin_current_thread(cpu) {
                tracing::debug!(%cpu, "failed to pin coordinator: {e}");
            }
        }

        let pipeline = Arc::new(Pipeline {
            config,
            executor_factory: self.executor_factory,
            generator_factory: self.generator_factory,
            transformer_factory: self.transformer_factory,
            event_recorder_factory,
        });
        let config = &pipeline.config;

        // Checking one takes time, so there is only one if it is needed.
        let permit = send_permit.or_else(|| config.max_requests.map(|_| SendPermit::unlimited()));
        if let (Some(permit), Some(n)) = (&permit, config.max_requests) {
            permit.allow_requests(n);
        }

        #[cfg(target_os = "linux")]
        if !simulated {
            if let Err(e) = crate::open_files::make_room(plan.max_open_files()) {
                tracing::debug!("no room for all sockets, opening them can take longer: {e}");
            }
            learn_io_uring();
        }

        let (events_tx, events_rx) = flume::unbounded();
        let (io_workers, links) = spawn_workers(&pipeline, &plan, &events_tx, permit.as_ref())?;
        // With the workers, so that a timer that comes late delays the start
        // instead of the first requests.
        let timer = plan.cpus.layout().timer;
        let setup = complete_setup(
            links,
            move || prepare_timer_thread(timer),
            (events_tx, &events_rx),
            external_commands.as_ref(),
            permit.clone(),
        )
        .and_then(|(timer_handle, start_timer, mut early_commands)| {
            if let Some(Err(_)) = ready_tx.map(|tx| tx.send(())) {
                return Err(NetAnvilError::Engine(
                    "nobody waits for the test any more, not starting it".into(),
                ));
            }
            let placement = match start_gate {
                Some(gate) => await_start(
                    &gate,
                    &events_rx,
                    external_commands.as_ref(),
                    &mut early_commands,
                )?,
                None => Placement::alone(plan.num_workers()),
            };
            Ok((timer_handle, start_timer, early_commands, placement))
        });
        let (timer_handle, start_timer, early_commands, placement) = setup?;

        let signals = signals.map(|poller| make_signal_source(poller, plan.control_interval));
        let signals = signals.transpose().map_err(|e| {
            NetAnvilError::Engine(format!("cannot start a thread for external signals: {e}"))
        })?;

        // The test starts: from here on, its files stay, however it ends.
        new_trace.start();
        if let Some(keep) = keep_event_records {
            keep();
        }

        let start_time = netanvil_clock::now() + START_LEAD;
        clock.start(start_time);
        if let Some(permit) = &permit {
            permit.count_from(start_time + plan.warmup);
        }
        for worker in &io_workers {
            let _ = worker.control_tx.send(WorkerControl::Start {
                at: start_time,
                measure_from: start_time + plan.warmup,
            });
        }

        let mut coordinator = Coordinator::new(
            rate_controller,
            io_workers,
            timer_handle,
            events_rx,
            start_time,
            config.duration,
            plan.control_interval,
        );
        if let Some(source) = signals {
            coordinator.set_external_signal_source(source);
        }
        configure_coordinator(&mut coordinator, config);
        if let Some(permit) = permit {
            coordinator.set_send_permit(permit);
        }
        coordinator.warmup_duration(plan.warmup);
        for command in early_commands {
            coordinator.handle_external_command(command);
        }
        let initial_rps = coordinator.initial_rate();
        let num_workers = plan.num_workers();
        let schedulers = build_schedulers(config, initial_rps, num_workers, placement, start_time);
        // If the thread is gone, the coordinator finds out why.
        let _ = start_timer.send(schedulers);
        if let Some(callback) = on_progress {
            coordinator.on_progress(callback);
        }
        if let Some(callback) = on_window {
            coordinator.on_window(callback);
        }
        if let Some(observer) = workers_observer {
            coordinator.watch_workers(observer);
        }
        if let Some(callback) = on_drain {
            coordinator.on_drain(callback);
        }
        if let Some(rx) = external_commands {
            coordinator.set_external_commands(rx);
        }
        if let Some(source) = pushed_signal_source {
            coordinator.set_pushed_signal_source(source);
        }
        coordinator.run()
    }
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// Everything derived from the config before any thread is started.
struct Plan {
    /// Held by the threads as well: one that is stuck keeps its CPU busy.
    cpus: Arc<CpuClaim>,
    control_interval: Duration,
    /// At most half the control interval, so that every coordinator tick sees
    /// fresh data from every worker.
    metrics_interval: Duration,
    /// Whether the workers have to say more often what they have counted.
    has_limits: bool,
    drain_timeout: Duration,
    /// Requests due during this time are not part of the results.
    warmup: Duration,
    /// Per worker, `None` = unlimited.
    in_flight_limit: Option<usize>,
    /// How many bytes of responses can wait for the plugin of each worker.
    max_response_bytes: usize,
    /// Whether workers that have a CPU of their own may spin.
    spin: bool,
}

impl Drop for Plan {
    fn drop(&mut self) {
        self.cpus.test_ended();
    }
}

impl Plan {
    fn new(config: &TestConfig, rate_can_be_overridden: bool) -> Result<Self> {
        let control_interval = config.control_interval;
        warn_if_too_short_for_adaptive(config);

        let simulated = netanvil_clock::is_simulated();
        // The machine would decide what the test counts.
        assert!(
            !(simulated && config.cores == 0),
            "`cores: 0` asks the machine how many workers to run. A test on a simulated clock \
             has to say how many it wants, to be the same everywhere"
        );
        let num_workers = placement::worker_count(config.cores);
        let cpus = Arc::new(match simulated {
            true => CpuClaim::of_no_cpus(num_workers),
            false => CpuClaim::new(num_workers)?,
        });
        tracing::info!("{}", cpus.describe());

        let rate_ceiling = (!rate_can_be_overridden).then(|| config.rate_ceiling());
        let in_flight_limit =
            config
                .max_in_flight
                .resolve(rate_ceiling, config.request_timeout(), num_workers);
        match in_flight_limit {
            Some(limit) => tracing::debug!(limit, "limit of requests in flight per worker"),
            None => tracing::debug!("no limit of requests in flight"),
        }

        Ok(Self {
            cpus,
            control_interval,
            metrics_interval: control_interval / 2,
            has_limits: !Limits::from_config(config).is_empty(),
            drain_timeout: config.effective_drain_timeout(),
            warmup: planned_warmup(config)?,
            in_flight_limit,
            // They take as much again as the plugin itself, at most.
            max_response_bytes: config
                .plugin
                .as_ref()
                .map_or(PluginLimits::default(), |plugin| plugin.limits)
                .memory_bytes(),
            // The kernel stops all threads if they use more than the quota.
            spin: config.spin
                && crate::isolation::cpu_quota().is_none_or(|cpus| cpus > num_workers),
        })
    }

    fn num_workers(&self) -> usize {
        self.layout().workers.len()
    }

    /// Every request needs at most one socket. It can get it before that of an
    /// earlier one is closed.
    #[cfg(target_os = "linux")]
    fn max_open_files(&self) -> usize {
        let requests = self.in_flight_limit.unwrap_or(usize::MAX);
        requests.saturating_mul(2 * self.num_workers())
    }

    fn layout(&self) -> &CoreLayout {
        self.cpus.layout()
    }
}

fn planned_warmup(config: &TestConfig) -> Result<Duration> {
    let warmup = config.warmup.unwrap_or_default();
    if !warmup.is_zero() && warmup >= config.duration {
        return Err(NetAnvilError::Config(format!(
            "warmup of {warmup:?} leaves nothing to measure in a test of {:?}",
            config.duration
        )));
    }
    if netanvil_clock::now()
        .checked_add(warmup.saturating_mul(2))
        .is_none()
    {
        return Err(NetAnvilError::Config(format!(
            "warmup of {warmup:?} is too long"
        )));
    }
    Ok(warmup)
}

fn warn_if_too_short_for_adaptive(config: &TestConfig) {
    if let Some(steady_state) = too_little_steady_state(config) {
        tracing::warn!(
            duration_secs = config.duration.as_secs_f64(),
            control_interval_secs = config.control_interval.as_secs_f64(),
            steady_state_secs = steady_state,
            "the test may be too short: the gains of its setpoints are tuned first, and then \
             the rate has to settle; consider a longer duration, a shorter control interval \
             (minimum 1s), or gains of your own"
        );
    }
}

/// How many seconds of the test are left when a setpoint has been reached, if
/// that is less than a quarter of them.
///
/// Slow-start consumes about half the test. Autotuning looks at the starting
/// point and at the response for 12 s each, or for at least 5 ticks. Limits need
/// no tuning, and hold from the first tick on.
fn too_little_steady_state(config: &TestConfig) -> Option<f64> {
    let RateConfig::Adaptive { constraints, .. } = &config.rate else {
        return None;
    };
    let is_tuned = |constraint: &ConstraintConfig| match constraint {
        ConstraintConfig::Setpoint(setpoint) => matches!(setpoint.gains, GainsConfig::Auto { .. }),
        ConstraintConfig::Threshold(_) => false,
    };
    if !constraints.iter().any(is_tuned) {
        return None;
    }
    let duration = config.duration.as_secs_f64();
    let control_interval = config.control_interval.as_secs_f64();
    let exploration = (10.0 * control_interval).max(24.0);
    let steady_state = duration / 2.0 - exploration;
    (steady_state < duration * 0.25).then_some(steady_state.max(0.0))
}

/// The schedulers of `num_workers` workers with a rate of `rps` altogether.
fn build_schedulers(
    config: &TestConfig,
    rps: f64,
    num_workers: usize,
    placement: Placement,
    start: Instant,
) -> Vec<Box<dyn RequestScheduler>> {
    let rps = rps / num_workers as f64;
    let duration = Some(config.duration);
    (placement.first_worker..)
        .take(num_workers)
        .map(|worker| -> Box<dyn RequestScheduler> {
            match config.scheduler {
                SchedulerConfig::ConstantRate => {
                    let phase = worker as f64 / placement.total_workers as f64;
                    Box::new(ConstantRateScheduler::with_phase(
                        rps, start, duration, phase,
                    ))
                }
                SchedulerConfig::Poisson { seed: Some(seed) } => Box::new(
                    PoissonScheduler::for_worker(rps, start, duration, seed, worker),
                ),
                SchedulerConfig::Poisson { seed: None } => {
                    Box::new(PoissonScheduler::new(rps, start, duration))
                }
            }
        })
        .collect()
}

/// The controllers' clock. Controllers are created before the workers are
/// ready, so their time only begins to run with the schedule.
struct ScheduleClock {
    epoch: Instant,
    started: OnceLock<Instant>,
}

impl ScheduleClock {
    fn new() -> Self {
        Self {
            epoch: netanvil_clock::now(),
            started: OnceLock::new(),
        }
    }

    fn start(&self, at: Instant) {
        let _ = self.started.set(at);
    }
}

impl Clock for ScheduleClock {
    fn now(&self) -> Instant {
        self.started.get().map_or(self.epoch, |start| {
            self.epoch + netanvil_clock::now().saturating_duration_since(*start)
        })
    }
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

/// What each worker thread needs to build its own request pipeline.
struct Pipeline<E: RequestExecutor, F> {
    config: TestConfig,
    executor_factory: F,
    generator_factory: crate::GenericGeneratorFactory<E::Spec>,
    transformer_factory: crate::GenericTransformerFactory<E::Spec>,
    event_recorder_factory: Option<crate::EventRecorderFactory>,
}

/// What a thread reports when it has ended: how, including panics. The run is
/// abandoned after a failure.
fn exit_event(thread: String, outcome: Outcome<std::result::Result<(), String>>) -> ThreadEvent {
    let error = match outcome {
        Ok(result) => result.err(),
        Err(payload) => Some(format!("panicked: {}", panic_message(&*payload))),
    };
    ThreadEvent::Exited(ThreadExit { thread, error })
}

fn started(thread: std::io::Result<JoinHandle>) -> Result<JoinHandle> {
    thread.map_err(|e| NetAnvilError::Engine(format!("cannot start thread: {e}")))
}

fn spawn_workers<E, F>(
    pipeline: &Arc<Pipeline<E, F>>,
    plan: &Plan,
    events_tx: &flume::Sender<ThreadEvent>,
    permit: Option<&SendPermit>,
) -> Result<(Vec<IoWorkerHandle>, Vec<WorkerLink>)>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    let mut handles = Vec::with_capacity(plan.num_workers());
    let mut links = Vec::with_capacity(plan.num_workers());
    for (core_id, &cpu) in plan.layout().workers.iter().enumerate() {
        let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(FIRE_CHANNEL_CAPACITY);
        let (control_tx, control_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded();
        let (recycle_tx, recycle_rx) = flume::unbounded::<MetricsSnapshot>();
        let (counts_tx, counts_rx) = flume::unbounded();
        let counting = plan.has_limits.then_some(Counting {
            tx: counts_tx,
            interval: LIMIT_CHECK_INTERVAL.min(plan.metrics_interval),
        });
        let worker = IoWorkerConfig {
            fire_rx,
            control_rx,
            metrics_tx,
            counting,
            recycle_rx,
            core_id,
            num_workers: plan.num_workers(),
            metrics_interval: plan.metrics_interval,
            drain_timeout: plan.drain_timeout,
            permit: permit.cloned(),
            spin: plan.spin && cpu.is_some(),
            max_response_bytes: plan.max_response_bytes,
            ready_tx: Some(events_tx.clone()),
        };
        let pipeline = pipeline.clone();
        let cpus = plan.cpus.clone();
        let in_flight_limit = plan.in_flight_limit;
        let name = format!("netanvil-io-{core_id}");
        let exit_tx = events_tx.clone();
        // On a simulated clock the worker is a task of this thread, with the
        // event loop of the simulation: nothing of the first step happens.
        let thread = started(thread::spawn_event_loop(
            name.clone(),
            move || {
                prepare_worker_thread(core_id, cpu);
                build_runtime(ProactorBuilder::new().coop_taskrun(true).taskrun_flag(true))
            },
            move || run_worker(pipeline, worker, in_flight_limit),
            move |outcome: Outcome<std::io::Result<()>>| {
                // The thread has its CPU until here.
                drop(cpus);
                let outcome = outcome
                    .map(|built| built.map_err(|e| format!("cannot create the I/O runtime: {e}")));
                let _ = exit_tx.send(exit_event(name, outcome));
            },
        ))?;
        handles.push(IoWorkerHandle {
            metrics_rx,
            counts_rx,
            recycle_tx,
            control_tx: control_tx.clone(),
            thread: Some(thread),
            core_id,
            cpu,
        });
        links.push(WorkerLink {
            fire_tx,
            control_tx,
        });
    }
    Ok((handles, links))
}

fn prepare_worker_thread(core_id: usize, cpu: Option<CpuId>) {
    match cpu {
        Some(cpu) => {
            if let Err(e) = pin_current_thread(cpu) {
                tracing::warn!(core_id, %cpu, "failed to pin I/O worker: {e}");
            }
        }
        None => tracing::warn!(core_id, "not enough free CPUs, not pinning I/O worker"),
    }

    #[cfg(target_os = "linux")]
    if leave_real_time() {
        tracing::info!(
            core_id,
            "I/O worker: not using the real-time priority that this process was started with"
        );
    }
    if !priority::set_nice(priority::WORKER) {
        tracing::debug!(core_id, "I/O worker: no right to raise the priority");
    }
}

/// Give up a real-time priority that this thread has inherited, for example from
/// `chrt`. Returns whether it had one.
///
/// A thread that is busy all the time must not have one: the kernel stops it for
/// about 50 ms of each second, all at once. A worker at its limit is, and it cannot
/// take [`Breaks`] without delaying all its requests and responses.
#[cfg(target_os = "linux")]
fn leave_real_time() -> bool {
    // SAFETY: only reads the policy of this thread.
    let policy = unsafe { libc::sched_getscheduler(0) } & !libc::SCHED_RESET_ON_FORK;
    if policy != libc::SCHED_FIFO && policy != libc::SCHED_RR {
        return false;
    }
    let param = libc::sched_param { sched_priority: 0 };
    // SAFETY: `param` is valid. No privilege is needed for less priority.
    if unsafe { libc::sched_setscheduler(0, libc::SCHED_OTHER, &param) } != 0 {
        let e = std::io::Error::last_os_error();
        tracing::warn!("cannot give up real-time priority: {e}");
    }
    true
}

/// Have compio ask the kernel which operations io_uring has, while there is still
/// a file for that. It remembers the answer for the whole process.
///
/// It would ask when a worker has its first operation, with an io_uring made for
/// that. If the process cannot open that file any more, compio takes it that the
/// kernel has none of the operations, and passes them to its pool of threads,
/// which cannot do them.
#[cfg(target_os = "linux")]
fn learn_io_uring() {
    // One of the operations. Nothing else depends on it here.
    if !compio::driver::is_uring_cmd_supported() {
        tracing::debug!("this kernel has no IORING_OP_URING_CMD, or io_uring cannot be used");
    }
}

/// Create a runtime with these options, or without them if the kernel does not
/// know them.
///
/// A worker asks for completions all the time. With `coop_taskrun` (Linux 5.19),
/// the kernel has them ready when it does, and no longer interrupts the worker
/// for each one.
///
/// Nothing in a worker may use compio's pool of blocking threads: the driver can
/// miss that one of them has finished, and then sleeps until something else
/// happens. That is rare, so a debug build has no such threads, and compio panics
/// when it wants one: then every test finds it. A release build keeps them,
/// because compio also needs them for operations that an old kernel does not have
/// in io_uring.
fn build_runtime(options: &ProactorBuilder) -> std::io::Result<Runtime> {
    let build = |mut options: ProactorBuilder| {
        if cfg!(debug_assertions) {
            options.thread_pool_limit(0);
        }
        RuntimeBuilder::new().with_proactor(options).build()
    };
    build(options.clone()).or_else(|error| {
        tracing::debug!("io_uring without cooperative task running: {error}");
        build(ProactorBuilder::new())
    })
}

/// What an I/O worker thread runs in its event loop: build the core-local
/// pipeline and run it.
async fn run_worker<E, F>(
    pipeline: Arc<Pipeline<E, F>>,
    worker: IoWorkerConfig,
    in_flight_limit: Option<usize>,
) where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E,
{
    let config = &pipeline.config;
    let core_id = worker.core_id;
    let generator = (pipeline.generator_factory)(core_id);
    let transformer = (pipeline.transformer_factory)(core_id);

    // Shared between executor (writer) and collector (reader).
    let http = config.protocol.http();
    let samples_health = http.is_some_and(|http| http.health_sample_rate > 0.0);
    let health_counters = samples_health.then(|| HealthCounters {
        affinity: Rc::new(CpuAffinityCounters::new()),
        tcp_health: Rc::new(TcpHealthCounters::new()),
    });

    let executor = (pipeline.executor_factory)(health_counters.clone());
    executor.set_in_flight_limit(in_flight_limit);
    let new_collector = || {
        let packet_source = executor.packet_counter_source().unwrap_or_default();
        let mut collector = match http {
            Some(http) => HdrMetricsCollector::with_packet_source(
                http.error_threshold,
                http.tracked_response_headers.clone(),
                http.check_md5,
                http.response_signal_headers.clone(),
                packet_source,
            ),
            // They have neither status codes nor headers.
            None => HdrMetricsCollector::with_packet_source(
                0,
                Vec::new(),
                false,
                Vec::new(),
                packet_source,
            ),
        };
        // The windows of the metrics are those of the clock of the requests.
        collector.set_clock(netanvil_clock::now);
        if let Some(counters) = &health_counters {
            collector.set_affinity_counters(counters.affinity.clone());
            collector.set_tcp_health_counters(counters.tcp_health.clone());
        }
        Rc::new(collector)
    };
    let metrics = WorkerMetrics {
        measured: new_collector(),
        warmup: config
            .warmup
            .filter(|warmup| !warmup.is_zero())
            .map(|_| new_collector()),
    };

    let event_recorder: Rc<dyn EventRecorder> = match &pipeline.event_recorder_factory {
        Some(factory) => Rc::from(factory(core_id)),
        None => Rc::new(NoopEventRecorder),
    };

    // A worker of a simulation that has computed until here is ahead of the
    // others. It is only ready when their clock has come this far.
    netanvil_clock::catch_up().await;
    io_worker_loop(
        worker,
        generator,
        Rc::new(transformer),
        Rc::new(executor),
        metrics,
        event_recorder,
        Rc::new(InFlightLimit::new(in_flight_limit)),
    )
    .await;
}

/// How often to look for commands before the test starts.
const SETUP_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Collect commands that arrive before the start. There is no result to return
/// for a test that is stopped by then, so that is an error.
fn take_early_commands(
    commands_rx: Option<&flume::Receiver<WorkerCommand>>,
    commands: &mut Vec<WorkerCommand>,
) -> Result<()> {
    for command in commands_rx.into_iter().flat_map(|rx| rx.try_iter()) {
        if matches!(
            command,
            WorkerCommand::Stop | WorkerCommand::EndLoad | WorkerCommand::StopNow
        ) {
            return Err(NetAnvilError::StoppedEarly);
        }
        commands.push(command);
    }
    Ok(())
}

/// Wait for the go-ahead, for as long as it takes. The threads are idle.
fn await_start(
    gate: &flume::Receiver<Placement>,
    events_rx: &flume::Receiver<ThreadEvent>,
    commands_rx: Option<&flume::Receiver<WorkerCommand>>,
    commands: &mut Vec<WorkerCommand>,
) -> Result<Placement> {
    loop {
        let go = netanvil_clock::blocking::recv_timeout(gate, SETUP_POLL_INTERVAL);
        for event in events_rx.try_iter() {
            if let ThreadEvent::Exited(exit) = event {
                return Err(NetAnvilError::Engine(exit.describe()));
            }
        }
        take_early_commands(commands_rx, commands)?;
        match go {
            Ok(placement) => return Ok(placement),
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => {
                return Err(NetAnvilError::Engine(
                    "the test was cancelled before it started".into(),
                ))
            }
        }
    }
}

/// Wait until every worker has built its pipeline and the timer thread runs, so
/// that setup time neither delays requests nor counts as latency.
///
/// Returns the commands that arrived in the meantime. Fails if a thread fails,
/// at the deadline, or on a stop command: there is no result to return then.
fn await_threads(
    num_threads: usize,
    events_rx: &flume::Receiver<ThreadEvent>,
    commands_rx: Option<&flume::Receiver<WorkerCommand>>,
    deadline: Instant,
) -> Result<Vec<WorkerCommand>> {
    let mut commands = Vec::new();
    let mut ready = 0;
    loop {
        take_early_commands(commands_rx, &mut commands)?;
        if ready == num_threads {
            return Ok(commands);
        }
        let failure = match netanvil_clock::blocking::recv_timeout(events_rx, SETUP_POLL_INTERVAL) {
            Ok(ThreadEvent::Ready) => {
                ready += 1;
                continue;
            }
            Ok(ThreadEvent::Exited(exit)) => exit.describe(),
            Err(flume::RecvTimeoutError::Timeout) if netanvil_clock::now() < deadline => continue,
            Err(flume::RecvTimeoutError::Timeout) => format!(
                "{} of {num_threads} threads did not get ready in time",
                num_threads - ready
            ),
            Err(flume::RecvTimeoutError::Disconnected) => {
                "all threads exited during startup".into()
            }
        };
        return Err(NetAnvilError::Engine(failure));
    }
}

/// Start the timer thread for these workers, and wait until it and the workers
/// are ready. Returns the commands that have arrived meanwhile.
fn complete_setup(
    links: Vec<WorkerLink>,
    prepare_timer: impl FnOnce() -> Breaks + Send + 'static,
    (events_tx, events_rx): (flume::Sender<ThreadEvent>, &flume::Receiver<ThreadEvent>),
    commands_rx: Option<&flume::Receiver<WorkerCommand>>,
    permit: Option<SendPermit>,
) -> Result<(
    TimerThreadHandle,
    flume::Sender<Schedulers>,
    Vec<WorkerCommand>,
)> {
    let num_threads = links.len() + 1;
    let (timer, start_timer) = spawn_timer(links, prepare_timer, events_tx, permit)?;
    let deadline = netanvil_clock::now() + SETUP_TIMEOUT;
    let early_commands = await_threads(num_threads, events_rx, commands_rx, deadline)?;
    Ok((timer, start_timer, early_commands))
}

type Schedulers = Vec<Box<dyn RequestScheduler>>;

/// Start a timer thread for these workers. After `prepare`, it reports that it
/// is ready and waits for the schedule, or for its sender to be dropped.
/// `prepare` returns the breaks the thread has to take.
fn spawn_timer(
    links: Vec<WorkerLink>,
    prepare: impl FnOnce() -> Breaks + Send + 'static,
    events_tx: flume::Sender<ThreadEvent>,
    permit: Option<SendPermit>,
) -> Result<(TimerThreadHandle, flume::Sender<Schedulers>)> {
    let (command_tx, command_rx) = flume::unbounded();
    let stats = TimerStats::new(links.len());
    let thread_stats = stats.clone();
    let (start_tx, start_rx) = flume::bounded::<Schedulers>(1);
    let ready_tx = events_tx.clone();
    let name = String::from("netanvil-timer");
    // The loop owns its thread. On a simulated clock it is a task of this one.
    let thread = started(thread::spawn_owned(
        name.clone(),
        move || {
            let breaks = prepare();
            async move {
                let _ = ready_tx.send(ThreadEvent::Ready);
                drop(ready_tx);
                if let Ok(schedulers) = owned::recv(&start_rx).await {
                    timer_task(schedulers, links, command_rx, thread_stats, permit, breaks).await;
                }
            }
        },
        move |outcome: Outcome<()>| {
            let _ = events_tx.send(exit_event(name, outcome.map(Ok)));
        },
    ))?;
    let handle = TimerThreadHandle {
        command_tx,
        thread: Some(thread),
        stats,
    };
    Ok((handle, start_tx))
}

/// Returns the breaks the thread has to take.
fn prepare_timer_thread(cpu: Option<CpuId>) -> Breaks {
    // A task of a simulation must not change the thread of its test.
    if netanvil_clock::is_simulated() {
        return Breaks::none();
    }
    if let Some(cpu) = cpu {
        if let Err(e) = pin_current_thread(cpu) {
            tracing::warn!(%cpu, "failed to pin timer thread: {e}");
        }
    }

    #[cfg(target_os = "linux")]
    return prioritize_timer(breaks::real_time_share(), || {
        let param = libc::sched_param { sched_priority: 50 };
        // SAFETY: `param` is valid. Requires CAP_SYS_NICE.
        unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) == 0 }
    });
    #[cfg(not(target_os = "linux"))]
    Breaks::none()
}

/// Try real-time priority first, if a share of the time is allowed for it, and
/// fall back to nice -20. Returns the breaks the thread has to take.
#[cfg(target_os = "linux")]
fn prioritize_timer(share: Option<f64>, set_real_time: impl FnOnce() -> bool) -> Breaks {
    if let Some(share) = share.filter(|_| set_real_time()) {
        tracing::info!(share, "timer thread: SCHED_FIFO priority 50");
        return Breaks::with_awake_share(share);
    }
    // Without breaks, an inherited one is no good either.
    leave_real_time();
    if priority::set_nice(priority::TIMER) {
        tracing::info!("timer thread: nice -20 (SCHED_FIFO unavailable)");
    } else {
        tracing::warn!("timer thread: failed to elevate priority");
    }
    Breaks::none()
}

/// Apply response signals and termination conditions from the config.
fn configure_coordinator(coordinator: &mut Coordinator, config: &TestConfig) {
    let http = config.protocol.http();
    if let Some(http) = http.filter(|http| !http.response_signal_headers.is_empty()) {
        coordinator.set_response_signal_configs(http.response_signal_headers.clone());
    }
    coordinator.set_drain_timeout(config.effective_drain_timeout());
    if let Some(plugin) = &config.plugin {
        coordinator.extend_exit_grace(plugin.limits.longest_step());
    }
    coordinator.set_limits(Limits::from_config(config));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing is tuned for limits.
    #[test]
    fn only_setpoints_with_tuned_gains_need_a_long_test() {
        let setpoint = |gains: &str| {
            format!(
                r#"{{ "type": "Setpoint", "id": "a", "metric": "LatencyP99",
                     "target": 50.0, "gains": {gains} }}"#
            )
        };
        let limit = r#"{ "type": "Threshold", "id": "b", "metric": "LatencyP99",
                         "threshold": 50.0 }"#;
        let tuned = setpoint(r#"{ "autotune_duration": "3s", "smoothing": 0.3 }"#);
        let manual = setpoint(r#"{ "kp": 0.1, "ki_per_s": 0.01, "kd_s": 0.0 }"#);
        for (constraints, secs, is_short) in [
            (limit.to_string(), 30, false),
            (manual, 30, false),
            (tuned.clone(), 30, true),
            (format!("{limit}, {tuned}"), 30, true),
            (tuned, 600, false),
        ] {
            let rate = format!(
                r#"{{ "type": "Adaptive", "bounds": {{ "min_rps": 1.0, "max_rps": 100.0 }},
                     "constraints": [{constraints}] }}"#
            );
            let config = TestConfig {
                rate: serde_json::from_str(&rate).unwrap_or_else(|e| panic!("{e}: {rate}")),
                duration: Duration::from_secs(secs),
                ..Default::default()
            };
            let found = too_little_steady_state(&config);
            assert_eq!(found.is_some(), is_short, "{secs} s: {rate}");
        }
    }

    /// Without them, the kernel stops the thread for 50 ms at a time.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_real_time_timer_takes_breaks() {
        // On a thread of its own, because this changes its priority.
        let share = |allowed, possible: bool| {
            let run = move || prioritize_timer(allowed, || possible).awake_share();
            std::thread::spawn(run).join().unwrap()
        };
        assert!((share(Some(0.6), true) - 0.6).abs() < 1e-9);
        assert_eq!(share(Some(0.6), false), 1.0);
        assert_eq!(share(None, true), 1.0);
        // The same with what this machine permits.
        let run = || {
            let breaks = prepare_timer_thread(None);
            // SAFETY: only asks for the policy of this thread.
            let policy = unsafe { libc::sched_getscheduler(0) };
            (policy == libc::SCHED_FIFO, breaks.awake_share() < 1.0)
        };
        let (is_real_time, takes_breaks) = std::thread::spawn(run).join().unwrap();
        assert_eq!(is_real_time, takes_breaks);
    }

    /// Such as from `chrt`. The kernel would stop them when they are busy.
    #[test]
    #[cfg(target_os = "linux")]
    fn threads_without_breaks_do_not_inherit_real_time_priority() {
        // SAFETY: `param` is valid, and only this thread is affected.
        let set = |policy, sched_priority| unsafe {
            let param = libc::sched_param { sched_priority };
            libc::sched_setscheduler(0, policy, &param) == 0
        };
        // SAFETY: only asks for the policy of this thread.
        let policy = || unsafe { libc::sched_getscheduler(0) };
        let prepare: [fn(); 2] = [
            || prepare_worker_thread(0, None),
            || {
                prioritize_timer(None, || true);
            },
        ];
        for prepare in prepare {
            for inherited in [libc::SCHED_FIFO, libc::SCHED_RR] {
                let run = move || {
                    if !set(inherited, 1) {
                        eprintln!("no right to use real-time priority, not tested");
                        return;
                    }
                    let inner = std::thread::spawn(move || {
                        assert_eq!(policy(), inherited);
                        prepare();
                        assert_eq!(policy(), libc::SCHED_OTHER);
                    });
                    inner.join().unwrap();
                };
                std::thread::spawn(run).join().unwrap();
            }
        }
    }

    #[test]
    fn a_kernel_that_does_not_know_an_option_gets_the_defaults() {
        // On its own, this is invalid on every kernel.
        let mut options = ProactorBuilder::new();
        options.taskrun_flag(true);
        let result = RuntimeBuilder::new().with_proactor(options.clone()).build();
        assert!(result.is_err());
        let runtime = build_runtime(&options).unwrap();
        assert_eq!(runtime.block_on(async { 7 }), 7);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn a_test_fails_if_a_worker_uses_the_threads_of_compio() {
        // The second gets the defaults, see above.
        for (coop_taskrun, taskrun_flag) in [(true, true), (false, true)] {
            let mut options = ProactorBuilder::new();
            options
                .coop_taskrun(coop_taskrun)
                .taskrun_flag(taskrun_flag);
            let runtime = build_runtime(&options).unwrap();
            let blocking = async { compio::runtime::spawn_blocking(|| ()).await };
            let work = || runtime.block_on(blocking);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            let panic = result.expect_err("compio has threads");
            let message = panic.downcast_ref::<&str>().unwrap();
            assert!(message.contains("thread pool is needed"), "{message}");
        }
    }
    use netanvil_types::{
        ExecutionResult, GenerateError, HttpRequestSpec, NextRequest, NoopPacketSource,
        RequestContext, RequestGenerator, RequestTransformer,
    };

    #[test]
    fn as_many_bytes_can_wait_for_a_plugin_as_it_can_use() {
        let mut config = TestConfig {
            plugin: Some(netanvil_types::PluginConfig {
                plugin_type: netanvil_types::PluginType::Lua,
                source: Vec::new(),
                limits: Default::default(),
            }),
            ..Default::default()
        };
        for memory_mb in [16, 300] {
            config.plugin.as_mut().unwrap().limits.memory_mb = memory_mb;
            let plan = Plan::new(&config, false).unwrap();
            assert_eq!(plan.max_response_bytes, (memory_mb as usize) << 20);
        }
    }

    #[test]
    fn a_rate_that_can_be_overridden_does_not_lower_the_in_flight_limit() {
        let config = TestConfig::default(); // 100 rps
        let limit = |external| Plan::new(&config, external).unwrap().in_flight_limit;
        assert!(limit(true) > limit(false));
    }

    #[test]
    fn threads_must_get_ready_in_time() {
        let (events_tx, events_rx) = flume::unbounded();
        events_tx.send(ThreadEvent::Ready).unwrap();
        let soon = || Instant::now() + Duration::from_millis(50);
        assert!(await_threads(1, &events_rx, None, soon()).is_ok());
        events_tx.send(ThreadEvent::Ready).unwrap();
        let error = await_threads(2, &events_rx, None, soon()).unwrap_err();
        assert!(error.to_string().contains("1 of 2 threads"), "{error}");
    }

    #[test]
    fn the_timer_is_ready_when_it_is_prepared() {
        let (events_tx, events_rx) = flume::unbounded();
        let (go, wait) = flume::bounded::<()>(0);
        let prepare = move || {
            wait.recv().unwrap();
            Breaks::none()
        };
        let (mut timer, start) = spawn_timer(vec![], prepare, events_tx, None).unwrap();
        let soon = || Instant::now() + Duration::from_millis(50);
        assert!(await_threads(1, &events_rx, None, soon()).is_err());
        go.send(()).unwrap();
        let later = Instant::now() + SETUP_TIMEOUT;
        assert!(await_threads(1, &events_rx, None, later).is_ok());

        // It ends if the test does not start.
        drop(start);
        timer.thread.take().unwrap().join().unwrap();
    }

    #[test]
    fn a_timer_that_cannot_be_prepared_fails_the_test() {
        let (events_tx, events_rx) = flume::unbounded();
        let prepare = || panic!("deliberate panic");
        let (_timer, _start) = spawn_timer(vec![], prepare, events_tx, None).unwrap();
        let later = Instant::now() + SETUP_TIMEOUT;
        let error = await_threads(1, &events_rx, None, later).unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains("netanvil-timer: panicked: deliberate"),
            "{error}"
        );
    }

    struct Unused;

    impl RequestGenerator for Unused {
        type Spec = HttpRequestSpec;

        fn generate(
            &mut self,
            _: &RequestContext,
        ) -> std::result::Result<HttpRequestSpec, GenerateError> {
            unreachable!()
        }
    }

    impl RequestTransformer for Unused {
        type Spec = HttpRequestSpec;

        fn transform(&self, _: HttpRequestSpec, _: &RequestContext) -> HttpRequestSpec {
            unreachable!()
        }
    }

    impl RequestExecutor for Unused {
        type Spec = HttpRequestSpec;
        type PacketSource = NoopPacketSource;

        async fn execute(&self, _: &HttpRequestSpec, _: &RequestContext) -> ExecutionResult {
            unreachable!()
        }
    }

    /// Also if it never gets ready and keeps its ends of their channels.
    #[test]
    fn workers_end_if_the_timer_cannot_be_prepared() {
        for hangs in [false, true] {
            let config = TestConfig {
                cores: 2,
                ..Default::default()
            };
            let plan = Plan::new(&config, false).unwrap();
            let pipeline = Arc::new(Pipeline {
                config,
                executor_factory: |_: Option<HealthCounters>| Unused,
                generator_factory: Box::new(|_| Box::new(Unused)),
                transformer_factory: Box::new(|_| Box::new(Unused)),
                event_recorder_factory: None,
            });
            let (events_tx, events_rx) = flume::unbounded();
            let (workers, links) = spawn_workers(&pipeline, &plan, &events_tx, None).unwrap();
            assert_eq!(workers.len(), 2);

            // It hangs until the end of this test.
            let (_finish, finished) = flume::bounded::<()>(0);
            let prepare = move || {
                if hangs {
                    let _ = finished.recv();
                }
                panic!("deliberate panic")
            };
            // Nobody waits for the deadline: a stop command has the same effect.
            let (commands, commands_rx) = flume::unbounded();
            if hangs {
                commands.send(WorkerCommand::Stop).unwrap();
            }
            let events = (events_tx, &events_rx);
            let setup = complete_setup(links, prepare, events, Some(&commands_rx), None);
            assert!(setup.is_err());
            drop((setup, workers));

            let mut running = 2;
            while running > 0 {
                let event = events_rx.recv_timeout(SETUP_TIMEOUT);
                let event = event.unwrap_or_else(|_| panic!("{running} still run, {hangs}"));
                if let ThreadEvent::Exited(exit) = event {
                    running -= usize::from(exit.thread.starts_with("netanvil-io"));
                }
            }
        }
    }

    #[test]
    fn constant_rate_workers_are_evenly_staggered() {
        let start = Instant::now();
        let first = |rps, workers, placement| -> Vec<_> {
            build_schedulers(&TestConfig::default(), rps, workers, placement, start)
                .iter()
                .map(|s| s.peek())
                .collect()
        };
        // 25 rps per worker: 40ms apart, so 10ms between workers.
        let expected = [0, 10, 20, 30].map(|ms| NextRequest::At(start + Duration::from_millis(ms)));
        assert_eq!(first(100.0, 4, Placement::alone(4)), expected);

        // The same on two machines of different sizes.
        let place = |first_worker| Placement {
            first_worker,
            total_workers: 4,
        };
        assert_eq!(first(25.0, 1, place(0)), expected[..1]);
        assert_eq!(first(75.0, 3, place(1)), expected[1..]);
    }

    /// Whatever the rate, the requests of a test do not depend on how many
    /// machines it runs on.
    #[test]
    fn several_agents_send_as_many_requests_as_one() {
        let config = TestConfig {
            duration: Duration::from_secs(4),
            ..Default::default()
        };
        let count = |rps: f64, agents: usize| -> usize {
            let send = |first_worker| {
                let placement = Placement {
                    first_worker,
                    total_workers: agents,
                };
                let rps = rps / agents as f64;
                let mut schedulers = build_schedulers(&config, rps, 1, placement, Instant::now());
                std::iter::from_fn(|| schedulers[0].next_request_time()).count()
            };
            (0..agents).map(send).sum()
        };
        for rps in [0.5, 83.25, 200.0, 1001.0] {
            let one = count(rps, 1);
            assert_eq!(one, (rps * 4.0).round() as usize);
            for agents in 2..=5 {
                assert_eq!(count(rps, agents), one, "{agents} agents at {rps}");
            }
        }
    }

    #[test]
    fn seeded_poisson_workers_differ_but_are_reproducible() {
        let config = TestConfig {
            scheduler: SchedulerConfig::Poisson { seed: Some(7) },
            ..Default::default()
        };
        let start = Instant::now();
        let first = |first_worker, workers| -> Vec<_> {
            let placement = Placement {
                first_worker,
                total_workers: 4,
            };
            build_schedulers(&config, 25.0 * workers as f64, workers, placement, start)
                .iter()
                .map(|s| s.peek())
                .collect()
        };
        let times = first(0, 4);
        assert_eq!(times, first(0, 4));
        // Whichever machines they run on.
        assert_eq!(times, [first(0, 1), first(1, 3)].concat());
        for (i, a) in times.iter().enumerate() {
            assert!(!times[i + 1..].contains(a), "{times:?}");
        }
    }

    /// Or a late one would send the first requests late.
    #[test]
    fn the_start_waits_for_the_timer_thread() {
        let is_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = is_ready.clone();
        let prepare = move || {
            std::thread::sleep(Duration::from_millis(300));
            ready.store(true, std::sync::atomic::Ordering::SeqCst);
            Breaks::none()
        };
        let (events_tx, events_rx) = flume::unbounded();
        // As if one worker was ready already.
        let link = WorkerLink {
            fire_tx: flume::bounded(1).0,
            control_tx: flume::unbounded().0,
        };
        events_tx.send(ThreadEvent::Ready).unwrap();
        complete_setup(vec![link], prepare, (events_tx, &events_rx), None, None).unwrap();
        assert!(is_ready.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn schedule_clock_stands_still_until_started() {
        let clock = ScheduleClock::new();
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(clock.now(), clock.epoch);
        clock.start(Instant::now() - Duration::from_secs(5));
        assert!(clock.now() >= clock.epoch + Duration::from_secs(5));
    }
}
