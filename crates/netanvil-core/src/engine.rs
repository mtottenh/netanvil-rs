//! Sets up and runs a load test: plans the thread layout, starts the worker
//! and timer threads, and hands over to the [`Coordinator`].

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use netanvil_metrics::HdrMetricsCollector;
use netanvil_types::{
    ConnectionPolicy, CpuAffinityCounters, EventRecorder, HealthCounters, HttpRequestSpec,
    MetricsSnapshot, NetAnvilError, NoopEventRecorder, RateConfig, RequestExecutor,
    RequestGenerator, RequestScheduler, RequestTransformer, Result, ScheduledRequest,
    SchedulerConfig, TcpHealthCounters, TestConfig, WorkerCommand, WorkerControl,
};

use crate::clock::Clock;
use crate::coordinator::{Coordinator, ProgressUpdate};
use crate::generator::SimpleGenerator;
use crate::handle::{IoWorkerHandle, ThreadEvent, ThreadExit};
use crate::in_flight::InFlightLimit;
use crate::io_worker::{io_worker_loop, panic_message, IoWorkerConfig, WorkerMetrics};
use crate::isolation::{self, AffinityGuard, CoreLayout};
use crate::result::TestResult;
use crate::scheduler::{is_valid_rate, ConstantRateScheduler, PoissonScheduler};
use crate::timer_thread::{
    timer_loop, TimerStats, TimerThreadHandle, WorkerLink, FIRE_CHANNEL_CAPACITY,
};
use crate::transformer::{ConnectionPolicyTransformer, HeaderTransformer, NoopTransformer};

/// Lower limit for the control interval.
const MIN_CONTROL_INTERVAL: Duration = Duration::from_secs(1);

/// How long workers may take to build their request pipelines.
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Time between the moment all workers are ready and the start of the
/// schedule. Leaves room to start the timer thread.
const START_LEAD: Duration = Duration::from_millis(5);

// ---------------------------------------------------------------------------
// Convenience entry points (use defaults from TestConfig for everything)
// ---------------------------------------------------------------------------

/// Run a load test with the given configuration and executor factory.
///
/// Uses `SimpleGenerator` (round-robin URLs) and `HeaderTransformer` from config.
/// For custom generators or transformers, use [`TestBuilder`].
pub fn run_test<E, F>(config: TestConfig, executor_factory: F) -> Result<TestResult>
where
    E: RequestExecutor<Spec = HttpRequestSpec> + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    TestBuilder::new(config, executor_factory).run()
}

/// Like `run_test`, but with a progress callback invoked each coordinator tick.
pub fn run_test_with_progress<E, F, P>(
    config: TestConfig,
    executor_factory: F,
    on_progress: P,
) -> Result<TestResult>
where
    E: RequestExecutor<Spec = HttpRequestSpec> + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
    P: FnMut(&ProgressUpdate) + 'static,
{
    TestBuilder::new(config, executor_factory)
        .on_progress(on_progress)
        .run()
}

/// Full-featured entry point: progress callback + external command channel.
///
/// The `external_command_rx` allows injecting `WorkerCommand`s into the
/// coordinator from outside (HTTP API, distributed leader, etc.).
pub fn run_test_with_api<E, F, P>(
    config: TestConfig,
    executor_factory: F,
    on_progress: P,
    external_command_rx: flume::Receiver<WorkerCommand>,
) -> Result<TestResult>
where
    E: RequestExecutor<Spec = HttpRequestSpec> + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
    P: FnMut(&ProgressUpdate) + 'static,
{
    TestBuilder::new(config, executor_factory)
        .on_progress(on_progress)
        .external_commands(external_command_rx)
        .run()
}

// ---------------------------------------------------------------------------
// TestBuilder: full control over all components
// ---------------------------------------------------------------------------

/// Optional connections between a test run and its surroundings.
#[derive(Default)]
pub struct TestOptions {
    /// Invoked each coordinator tick, on the thread that runs the test.
    pub on_progress: Option<crate::ProgressCallback>,
    /// Commands for mid-test control (HTTP API, distributed leader).
    pub external_commands: Option<flume::Receiver<WorkerCommand>>,
    /// Push-based signals, read each coordinator tick. They override polled
    /// signals (from config) with the same key.
    pub pushed_signal_source: Option<crate::SignalSourceFn>,
    /// Creates a per-request event recorder for each I/O worker.
    pub event_recorder_factory: Option<crate::EventRecorderFactory>,
    /// Notified once all workers are ready and the test starts. If nobody
    /// listens any more by then, the test is not started.
    pub ready_tx: Option<flume::Sender<()>>,
}

/// Builder for configuring and running a load test.
///
/// Each factory is called once per I/O worker, on that worker's thread, to
/// create a core-local instance (the shared-nothing, thread-per-core design).
///
/// [`new`](Self::new) is for HTTP and derives the generator and transformer
/// from the config. Other protocols have no such defaults and use
/// [`with_pipeline`](Self::with_pipeline).
///
/// # Quick start
///
/// ```ignore
/// use netanvil_core::TestBuilder;
/// use netanvil_http::HttpExecutor;
/// use netanvil_types::TestConfig;
/// use std::time::Duration;
///
/// let result = TestBuilder::new(TestConfig::default(), |_health| {
///     HttpExecutor::with_timeout(Duration::from_secs(30))
/// })
/// .run()
/// .unwrap();
/// ```
///
/// # Custom generator
///
/// ```ignore
/// let result = TestBuilder::new(config, executor_factory)
///     .generator_factory(move |core_id| {
///         Box::new(CacheBustGenerator {
///             base_url: url.clone(),
///             counter: core_id as u64 * 1_000_000,
///         })
///     })
///     .run()
///     .unwrap();
/// ```
pub struct TestBuilder<E, F>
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

impl<E, F> TestBuilder<E, F>
where
    E: RequestExecutor<Spec = HttpRequestSpec> + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    /// Create a builder for an HTTP test.
    ///
    /// The executor factory receives `Some` counters when
    /// `config.health_sample_rate > 0`, `None` otherwise. The executor should
    /// pass these counters to its connection health observation layer.
    ///
    /// Generates requests with `SimpleGenerator` from the config's `targets`
    /// and `method`, and applies its `headers` and connection policy.
    pub fn new(config: TestConfig, executor_factory: F) -> Self {
        let generator_factory = default_http_generator(&config);
        let transformer_factory = default_http_transformer(&config);
        Self::with_pipeline(
            config,
            executor_factory,
            generator_factory,
            transformer_factory,
        )
    }
}

impl<E, F> TestBuilder<E, F>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    /// Create a builder for any protocol, with explicit factories for the
    /// whole request pipeline.
    pub fn with_pipeline(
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

    /// Set a custom generator factory. Called once per I/O worker core.
    ///
    /// The closure receives the `core_id` (0-based) so generators can
    /// partition their state space (e.g., different URL ranges per core,
    /// disjoint user ID pools, etc.).
    pub fn generator_factory(
        mut self,
        factory: impl Fn(usize) -> Box<dyn RequestGenerator<Spec = E::Spec>> + Send + Sync + 'static,
    ) -> Self {
        self.generator_factory = Box::new(factory);
        self
    }

    /// Set a custom transformer factory. Called once per I/O worker core.
    pub fn transformer_factory(
        mut self,
        factory: impl Fn(usize) -> Box<dyn RequestTransformer<Spec = E::Spec>> + Send + Sync + 'static,
    ) -> Self {
        self.transformer_factory = Box::new(factory);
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

    /// Set a push-based signal source. Read each coordinator tick.
    /// Pushed signals override polled signals (from config) with the same key.
    /// Typically wired to `SharedState::drain_pushed_signals()` for `PUT /signal`.
    pub fn pushed_signal_source(mut self, f: impl FnMut() -> Vec<(String, f64)> + 'static) -> Self {
        self.options.pushed_signal_source = Some(Box::new(f));
        self
    }

    /// Set a per-request event recorder factory. Called once per I/O worker core.
    pub fn event_recorder_factory(mut self, factory: crate::EventRecorderFactory) -> Self {
        self.options.event_recorder_factory = Some(factory);
        self
    }

    /// Set a readiness signal. Fired once all workers are ready. If the receiver
    /// is gone by then, the test fails instead of sending unsupervised load.
    pub fn ready_signal(mut self, tx: flume::Sender<()>) -> Self {
        self.options.ready_tx = Some(tx);
        self
    }

    /// Build and run the test. Blocks until completion.
    ///
    /// Fails if the configuration is unusable, if the workers do not get ready
    /// or are told to stop before that, or if a worker or the timer thread
    /// fails while the test is running.
    pub fn run(self) -> Result<TestResult> {
        let TestOptions {
            on_progress,
            external_commands,
            pushed_signal_source,
            event_recorder_factory,
            ready_tx,
        } = self.options;
        let config = self.config;
        let plan = Plan::new(&config, external_commands.is_some())?;

        // The controller comes first: if it cannot be built, no thread has to
        // be cleaned up. Its clock stands still until the schedule starts.
        let clock = Arc::new(ScheduleClock::new());
        let rate_controller = crate::build_rate_controller(
            &config.rate,
            plan.control_interval,
            clock.epoch,
            config.duration,
            clock.clone(),
            config.control_trace.as_deref(),
        );
        let initial_rps = rate_controller.current_rate();

        // The coordinator runs on this thread. Pin it before spawning anything,
        // so that threads started by libraries stay off the hot cores.
        let _restore_affinity = AffinityGuard::save();
        if let Some(cpu) = plan.layout.coordinator {
            if !isolation::pin_current_thread(cpu) {
                tracing::debug!(cpu, "failed to pin coordinator");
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

        let (events_tx, events_rx) = flume::unbounded();
        let (io_workers, links) = spawn_workers(&pipeline, &plan, &events_tx)?;
        let setup = await_workers(
            io_workers.len(),
            &events_rx,
            external_commands.as_ref(),
            Instant::now() + SETUP_TIMEOUT,
        )
        .and_then(|early_commands| match ready_tx.map(|tx| tx.send(())) {
            Some(Err(_)) => Err(NetAnvilError::Engine(
                "nobody waits for the test any more, not starting it".into(),
            )),
            _ => Ok(early_commands),
        });
        let early_commands = setup.map_err(|error| {
            abort_workers(&io_workers);
            error
        })?;

        let start_time = Instant::now() + START_LEAD;
        clock.start(start_time);
        for worker in &io_workers {
            let _ = worker.control_tx.send(WorkerControl::Start {
                at: start_time,
                measure_from: start_time + plan.warmup,
            });
        }
        let schedulers = build_schedulers(config, initial_rps, plan.num_workers(), start_time);
        let timer_handle =
            spawn_timer(schedulers, links, plan.layout.timer, events_tx).map_err(|error| {
                abort_workers(&io_workers);
                error
            })?;

        let mut coordinator = Coordinator::new(
            rate_controller,
            io_workers,
            timer_handle,
            events_rx,
            start_time,
            config.duration,
            plan.control_interval,
        );
        configure_coordinator(&mut coordinator, config);
        coordinator.warmup_duration(plan.warmup);
        for command in early_commands {
            coordinator.handle_external_command(command);
        }
        if let Some(callback) = on_progress {
            coordinator.on_progress(callback);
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

/// [`TestBuilder`] for non-HTTP protocols.
pub struct GenericTestBuilder;

impl GenericTestBuilder {
    /// Shorthand for [`TestBuilder::with_pipeline`].
    #[allow(clippy::new_ret_no_self)]
    pub fn new<E, F>(
        config: TestConfig,
        executor_factory: F,
        generator_factory: crate::GenericGeneratorFactory<E::Spec>,
        transformer_factory: crate::GenericTransformerFactory<E::Spec>,
    ) -> TestBuilder<E, F>
    where
        E: RequestExecutor + 'static,
        F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
    {
        TestBuilder::with_pipeline(
            config,
            executor_factory,
            generator_factory,
            transformer_factory,
        )
    }
}

fn default_http_generator(config: &TestConfig) -> crate::GeneratorFactory {
    let targets = config.targets.clone();
    let method_str = config.method.clone();
    Box::new(move |_core_id| {
        let method: http::Method = method_str.parse().unwrap_or(http::Method::GET);
        Box::new(SimpleGenerator::new(targets.clone(), method))
    })
}

fn default_http_transformer(config: &TestConfig) -> crate::TransformerFactory {
    let headers = config.headers.clone();
    let conn_policy = config.connections.connection_policy.clone();
    Box::new(move |_core_id| {
        let base: Box<dyn RequestTransformer<Spec = HttpRequestSpec>> = if headers.is_empty() {
            Box::new(NoopTransformer)
        } else {
            Box::new(HeaderTransformer::new(headers.clone()))
        };
        match &conn_policy {
            ConnectionPolicy::KeepAlive => base,
            policy => Box::new(ConnectionPolicyTransformer::new(base, policy.clone())),
        }
    })
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// Everything derived from the config before any thread is started.
struct Plan {
    layout: CoreLayout,
    control_interval: Duration,
    /// Half the control interval, so that every coordinator tick sees fresh
    /// data from every worker.
    metrics_interval: Duration,
    drain_timeout: Duration,
    /// Requests due during this time are not part of the results.
    warmup: Duration,
    /// Per worker, `None` = unlimited.
    in_flight_limit: Option<usize>,
}

impl Plan {
    fn new(config: &TestConfig, rate_can_be_overridden: bool) -> Result<Self> {
        validate_rates(&config.rate)?;

        let control_interval = config.control_interval.max(MIN_CONTROL_INTERVAL);
        if control_interval != config.control_interval {
            tracing::warn!(
                control_interval_ms = config.control_interval.as_millis(),
                "control_interval below 1s floor, clamping to 1s"
            );
        }
        warn_if_too_short_for_adaptive(config, control_interval);

        let num_workers = match config.num_cores {
            0 => isolation::default_worker_count(),
            n => n,
        };
        let allowed = isolation::allowed_cpus();
        let layout = CoreLayout::new(&allowed, num_workers);
        tracing::info!(allowed_cpus = ?allowed, ?layout, "thread pinning layout");

        let rate_ceiling = (!rate_can_be_overridden).then(|| config.rate_ceiling());
        let in_flight_limit = config.connections.max_in_flight_per_core.resolve(
            rate_ceiling,
            config.connections.request_timeout,
            num_workers,
        );

        Ok(Self {
            layout,
            control_interval,
            metrics_interval: control_interval / 2,
            drain_timeout: config.effective_drain_timeout(),
            warmup: planned_warmup(config)?,
            in_flight_limit,
        })
    }

    fn num_workers(&self) -> usize {
        self.layout.workers.len()
    }
}

/// Reject rates that no schedule can follow. Zero is allowed: it means paused.
fn validate_rates(rate: &RateConfig) -> Result<()> {
    let check = |what: &str, rps: f64| {
        if is_valid_rate(rps) {
            Ok(())
        } else {
            Err(NetAnvilError::Config(format!(
                "{what} must be a finite, non-negative number, got {rps}"
            )))
        }
    };
    match rate {
        RateConfig::Static { rps } => check("request rate", *rps),
        RateConfig::Step { steps } if steps.is_empty() => Err(NetAnvilError::Config(
            "step rate needs at least one step".into(),
        )),
        RateConfig::Step { steps } => steps
            .iter()
            .try_for_each(|(_, rps)| check("step rate", *rps)),
        RateConfig::Adaptive {
            bounds,
            warmup,
            initial_rps,
            ..
        } => {
            check("minimum rate", bounds.min_rps)?;
            check("maximum rate", bounds.max_rps)?;
            if bounds.min_rps > bounds.max_rps {
                return Err(NetAnvilError::Config(format!(
                    "minimum rate {} exceeds maximum rate {}",
                    bounds.min_rps, bounds.max_rps
                )));
            }
            if let Some(warmup) = warmup {
                check("warmup rate", warmup.rps)?;
            }
            initial_rps.map_or(Ok(()), |rps| check("initial rate", rps))
        }
    }
}

fn planned_warmup(config: &TestConfig) -> Result<Duration> {
    let warmup = config.warmup_duration.unwrap_or_default();
    if !warmup.is_zero() && warmup >= config.duration {
        return Err(NetAnvilError::Config(format!(
            "warmup of {warmup:?} leaves nothing to measure in a test of {:?}",
            config.duration
        )));
    }
    if Instant::now()
        .checked_add(warmup.saturating_mul(2))
        .is_none()
    {
        return Err(NetAnvilError::Config(format!(
            "warmup of {warmup:?} is too long"
        )));
    }
    Ok(warmup)
}

/// Slow-start consumes about half the test, exploration about 8 ticks.
fn warn_if_too_short_for_adaptive(config: &TestConfig, control_interval: Duration) {
    if !matches!(config.rate, RateConfig::Adaptive { .. }) {
        return;
    }
    let duration = config.duration.as_secs_f64();
    let steady_state = duration / 2.0 - 8.0 * control_interval.as_secs_f64();
    if steady_state < duration * 0.25 {
        tracing::warn!(
            duration_secs = duration,
            control_interval_secs = control_interval.as_secs_f64(),
            steady_state_secs = steady_state.max(0.0),
            "test may be too short for PID to reach steady state; \
             consider increasing duration or reducing control_interval (minimum 1s)"
        );
    }
}

fn build_schedulers(
    config: &TestConfig,
    total_rps: f64,
    num_workers: usize,
    start: Instant,
) -> Vec<Box<dyn RequestScheduler>> {
    let rps = total_rps / num_workers as f64;
    let duration = Some(config.duration);
    (0..num_workers)
        .map(|worker| -> Box<dyn RequestScheduler> {
            match config.scheduler {
                SchedulerConfig::ConstantRate => {
                    let phase = worker as f64 / num_workers as f64;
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
            epoch: Instant::now(),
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
            self.epoch + Instant::now().saturating_duration_since(*start)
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

/// Start a thread that reports how it ended, including panics.
fn spawn_reporting(
    name: String,
    events_tx: flume::Sender<ThreadEvent>,
    body: impl FnOnce() -> std::result::Result<(), String> + Send + 'static,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.clone())
        .spawn(move || {
            // Unwind safety: everything the body owns is dropped by unwinding,
            // and the run is abandoned after a failure.
            let error = match catch_unwind(AssertUnwindSafe(body)) {
                Ok(result) => result.err(),
                Err(payload) => Some(format!("panicked: {}", panic_message(&*payload))),
            };
            let _ = events_tx.send(ThreadEvent::Exited(ThreadExit {
                thread: name,
                error,
            }));
        })
        .map_err(|e| NetAnvilError::Engine(format!("cannot start thread: {e}")))
}

fn spawn_workers<E, F>(
    pipeline: &Arc<Pipeline<E, F>>,
    plan: &Plan,
    events_tx: &flume::Sender<ThreadEvent>,
) -> Result<(Vec<IoWorkerHandle>, Vec<WorkerLink>)>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    let mut handles = Vec::with_capacity(plan.num_workers());
    let mut links = Vec::with_capacity(plan.num_workers());
    for (core_id, &cpu) in plan.layout.workers.iter().enumerate() {
        let (fire_tx, fire_rx) = flume::bounded::<ScheduledRequest>(FIRE_CHANNEL_CAPACITY);
        let (control_tx, control_rx) = flume::unbounded();
        let (metrics_tx, metrics_rx) = flume::unbounded();
        let (recycle_tx, recycle_rx) = flume::unbounded::<MetricsSnapshot>();
        let worker = IoWorkerConfig {
            fire_rx,
            control_rx,
            metrics_tx,
            recycle_rx,
            core_id,
            metrics_interval: plan.metrics_interval,
            drain_timeout: plan.drain_timeout,
        };
        let pipeline = pipeline.clone();
        let in_flight_limit = plan.in_flight_limit;
        let ready_tx = events_tx.clone();
        let thread = spawn_reporting(
            format!("netanvil-io-{core_id}"),
            events_tx.clone(),
            move || {
                prepare_worker_thread(core_id, cpu);
                run_worker(&pipeline, worker, in_flight_limit, ready_tx)
            },
        )
        // Workers started earlier exit by themselves: dropping `links` closes
        // their fire channels.
        ?;
        handles.push(IoWorkerHandle {
            metrics_rx,
            recycle_tx,
            control_tx: control_tx.clone(),
            thread: Some(thread),
            core_id,
        });
        links.push(WorkerLink {
            fire_tx,
            control_tx,
        });
    }
    Ok((handles, links))
}

fn prepare_worker_thread(core_id: usize, cpu: Option<usize>) {
    match cpu {
        Some(cpu) if !isolation::pin_current_thread(cpu) => {
            tracing::warn!(core_id, cpu, "failed to pin I/O worker");
        }
        Some(_) => {}
        None => tracing::warn!(core_id, "more I/O workers than CPUs, not pinning"),
    }

    // Elevate I/O worker priority (nice -10)
    #[cfg(target_os = "linux")]
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -10) } != 0 {
        tracing::debug!(core_id, "I/O worker: nice -10 failed (not privileged)");
    }
}

/// Body of an I/O worker thread: build the core-local pipeline and run it.
fn run_worker<E, F>(
    pipeline: &Pipeline<E, F>,
    worker: IoWorkerConfig,
    in_flight_limit: Option<usize>,
    ready_tx: flume::Sender<ThreadEvent>,
) -> std::result::Result<(), String>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E,
{
    let config = &pipeline.config;
    let core_id = worker.core_id;
    let runtime = compio::runtime::RuntimeBuilder::new()
        .build()
        .map_err(|e| format!("cannot create the I/O runtime: {e}"))?;

    runtime.block_on(async {
        let generator = (pipeline.generator_factory)(core_id);
        let transformer = (pipeline.transformer_factory)(core_id);

        // Shared between executor (writer) and collector (reader).
        let health_counters = (config.health_sample_rate > 0.0).then(|| HealthCounters {
            affinity: Rc::new(CpuAffinityCounters::new()),
            tcp_health: Rc::new(TcpHealthCounters::new()),
        });

        let executor = (pipeline.executor_factory)(health_counters.clone());
        let new_collector = || {
            let packet_source = executor.packet_counter_source().unwrap_or_default();
            let mut collector = HdrMetricsCollector::with_packet_source(
                config.error_status_threshold,
                config.tracked_response_headers.clone(),
                config.md5_check_enabled,
                config.response_signal_headers.clone(),
                packet_source,
            );
            if let Some(counters) = &health_counters {
                collector.set_affinity_counters(counters.affinity.clone());
                collector.set_tcp_health_counters(counters.tcp_health.clone());
            }
            Rc::new(collector)
        };
        let metrics = WorkerMetrics {
            measured: new_collector(),
            warmup: config
                .warmup_duration
                .filter(|warmup| !warmup.is_zero())
                .map(|_| new_collector()),
        };

        let event_recorder: Rc<dyn EventRecorder> = match &pipeline.event_recorder_factory {
            Some(factory) => Rc::from(factory(core_id)),
            None => Rc::new(NoopEventRecorder),
        };

        let _ = ready_tx.send(ThreadEvent::WorkerReady);
        drop(ready_tx);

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
    });
    Ok(())
}

/// Wait until every worker has built its pipeline, so that setup time neither
/// delays requests nor counts as latency.
///
/// Returns the commands that arrived in the meantime. Fails if a worker fails,
/// at the deadline, or on a stop command: there is no result to return then.
fn await_workers(
    num_workers: usize,
    events_rx: &flume::Receiver<ThreadEvent>,
    commands_rx: Option<&flume::Receiver<WorkerCommand>>,
    deadline: Instant,
) -> Result<Vec<WorkerCommand>> {
    /// How often to look for commands.
    const POLL_INTERVAL: Duration = Duration::from_millis(20);

    let mut commands = Vec::new();
    let mut ready = 0;
    loop {
        for command in commands_rx.into_iter().flat_map(|rx| rx.try_iter()) {
            if matches!(command, WorkerCommand::Stop) {
                return Err(NetAnvilError::Engine(
                    "stopped before the test started".into(),
                ));
            }
            commands.push(command);
        }
        if ready == num_workers {
            return Ok(commands);
        }
        let failure = match events_rx.recv_timeout(POLL_INTERVAL) {
            Ok(ThreadEvent::WorkerReady) => {
                ready += 1;
                continue;
            }
            Ok(ThreadEvent::Exited(exit)) => exit.describe(),
            Err(flume::RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
            Err(flume::RecvTimeoutError::Timeout) => format!(
                "{} of {num_workers} workers did not get ready in time",
                num_workers - ready
            ),
            Err(flume::RecvTimeoutError::Disconnected) => {
                "all workers exited during startup".into()
            }
        };
        return Err(NetAnvilError::Engine(failure));
    }
}

fn abort_workers(workers: &[IoWorkerHandle]) {
    for worker in workers {
        let _ = worker.control_tx.send(WorkerControl::Abort);
    }
}

fn spawn_timer(
    schedulers: Vec<Box<dyn RequestScheduler>>,
    links: Vec<WorkerLink>,
    cpu: Option<usize>,
    events_tx: flume::Sender<ThreadEvent>,
) -> Result<TimerThreadHandle> {
    let (command_tx, command_rx) = flume::unbounded();
    let stats = TimerStats::new();
    let thread_stats = stats.clone();
    let thread = spawn_reporting("netanvil-timer".into(), events_tx, move || {
        prepare_timer_thread(cpu);
        timer_loop(schedulers, links, command_rx, thread_stats);
        Ok(())
    })?;
    Ok(TimerThreadHandle {
        command_tx,
        thread: Some(thread),
        stats,
    })
}

fn prepare_timer_thread(cpu: Option<usize>) {
    if let Some(cpu) = cpu {
        if !isolation::pin_current_thread(cpu) {
            tracing::warn!(cpu, "failed to pin timer thread");
        }
    }

    // Elevate timer priority: try SCHED_FIFO first, fall back to nice -20
    #[cfg(target_os = "linux")]
    unsafe {
        let param = libc::sched_param { sched_priority: 50 };
        if libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) == 0 {
            tracing::info!("timer thread: SCHED_FIFO priority 50");
        } else if libc::setpriority(libc::PRIO_PROCESS, 0, -20) == 0 {
            // SCHED_FIFO requires CAP_SYS_NICE
            tracing::info!("timer thread: nice -20 (SCHED_FIFO unavailable)");
        } else {
            tracing::warn!("timer thread: failed to elevate priority");
        }
    }
}

/// Apply signal sources and termination conditions from the config.
fn configure_coordinator(coordinator: &mut Coordinator, config: &TestConfig) {
    // Pull-based external signals (e.g. a server load metric)
    if let Some(source) = crate::signal::make_signal_source(
        config.external_metrics_url.as_deref(),
        config.external_metrics_field.as_deref(),
    ) {
        coordinator.set_external_signal_source(source);
    }
    if !config.response_signal_headers.is_empty() {
        coordinator.set_response_signal_configs(config.response_signal_headers.clone());
    }
    coordinator.set_drain_timeout(config.effective_drain_timeout());
    if let Some(n) = config.max_requests {
        coordinator.max_requests(n);
    }
    if let Some(n) = config.autostop_threshold {
        coordinator.autostop_threshold(n);
    }
    if let Some(n) = config.refusestop_threshold {
        coordinator.refusestop_threshold(n);
    }
    if let Some(n) = config.target_bytes {
        coordinator.target_bytes(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::{BoundsConfig, NextRequest};

    #[test]
    fn invalid_rates_are_config_errors() {
        for rps in [f64::NAN, f64::INFINITY, -1.0] {
            for rate in [
                RateConfig::Static { rps },
                RateConfig::Step {
                    steps: vec![(Duration::ZERO, 10.0), (Duration::from_secs(1), rps)],
                },
            ] {
                let error = validate_rates(&rate).unwrap_err();
                assert!(matches!(error, NetAnvilError::Config(_)), "{error}");
            }
        }
        assert!(validate_rates(&RateConfig::Step { steps: vec![] }).is_err());
        assert!(validate_rates(&RateConfig::Static { rps: 0.0 }).is_ok());
    }

    #[test]
    fn a_minimum_rate_above_the_maximum_is_a_config_error() {
        let rate = |min_rps, max_rps| RateConfig::Adaptive {
            bounds: BoundsConfig { min_rps, max_rps },
            warmup: None,
            initial_rps: None,
            constraints: vec![],
            increase: None,
            cooldown: None,
            floor: None,
            rate_change_limits: None,
        };
        assert!(validate_rates(&rate(1.0, 1.0)).is_ok());
        let error = validate_rates(&rate(2.0, 1.0)).unwrap_err();
        assert!(matches!(error, NetAnvilError::Config(_)), "{error}");
    }

    #[test]
    fn a_rate_that_can_be_overridden_does_not_lower_the_in_flight_limit() {
        let config = TestConfig::default(); // 100 rps
        let limit = |external| Plan::new(&config, external).unwrap().in_flight_limit;
        assert!(limit(true) > limit(false));
    }

    #[test]
    fn workers_must_get_ready_in_time() {
        let (events_tx, events_rx) = flume::unbounded();
        events_tx.send(ThreadEvent::WorkerReady).unwrap();
        let soon = || Instant::now() + Duration::from_millis(50);
        assert!(await_workers(1, &events_rx, None, soon()).is_ok());
        events_tx.send(ThreadEvent::WorkerReady).unwrap();
        let error = await_workers(2, &events_rx, None, soon()).unwrap_err();
        assert!(error.to_string().contains("1 of 2 workers"), "{error}");
    }

    #[test]
    fn constant_rate_workers_are_evenly_staggered() {
        let start = Instant::now();
        let schedulers = build_schedulers(&TestConfig::default(), 100.0, 4, start);
        let first: Vec<_> = schedulers.iter().map(|s| s.peek()).collect();
        // 25 rps per worker: 40ms apart, so 10ms between workers.
        let expected = [0, 10, 20, 30].map(|ms| NextRequest::At(start + Duration::from_millis(ms)));
        assert_eq!(first, expected);
    }

    #[test]
    fn seeded_poisson_workers_differ_but_are_reproducible() {
        let config = TestConfig {
            scheduler: SchedulerConfig::Poisson { seed: Some(7) },
            ..Default::default()
        };
        let start = Instant::now();
        let first = || -> Vec<_> {
            build_schedulers(&config, 100.0, 4, start)
                .iter()
                .map(|s| s.peek())
                .collect()
        };
        let times = first();
        assert_eq!(times, first());
        for (i, a) in times.iter().enumerate() {
            assert!(!times[i + 1..].contains(a), "{times:?}");
        }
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
