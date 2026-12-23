use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::command::{TimerCommand, WorkerCommand, WorkerControl};
use netanvil_metrics::{AggregateMetrics, LatencyHistograms};
use netanvil_types::{
    MetricsSnapshot, MetricsSummary, NetAnvilError, PacketCounterDeltas, RateController,
    RateDecision, Result, SaturationAssessment, SaturationInfo,
};

use crate::handle::{IoWorkerHandle, ThreadEvent, ThreadExit};
use crate::result::TestResult;
use crate::saturation::{self, Load, StallDetector};
use crate::scheduler::is_valid_rate;
use crate::timer_thread::TimerThreadHandle;

/// Time that threads get to exit beyond the drain timeout. Workers enforce the
/// drain timeout themselves, so exceeding this means that one is stuck.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Sliding window for smoothing reported RPS / throughput.
///
/// Uses struct-of-arrays layout so aggregation iterates contiguous
/// `&[u64]` slices — one cache line per counter field.
struct SlidingWindow {
    timestamps: VecDeque<Instant>,
    total_requests: VecDeque<u64>,
    total_errors: VecDeque<u64>,
    bytes_sent: VecDeque<u64>,
    bytes_received: VecDeque<u64>,
    /// Requests that the target rate called for.
    expected: VecDeque<f64>,
    window_duration: Duration,
    /// Start of the interval that the oldest entry covers.
    covered_since: Instant,
}

impl SlidingWindow {
    fn new(window_duration: Duration, start: Instant) -> Self {
        Self {
            timestamps: VecDeque::new(),
            total_requests: VecDeque::new(),
            total_errors: VecDeque::new(),
            bytes_sent: VecDeque::new(),
            bytes_received: VecDeque::new(),
            expected: VecDeque::new(),
            window_duration,
            covered_since: start,
        }
    }

    /// Push one tick's worth of counters.
    fn push(
        &mut self,
        now: Instant,
        expected: f64,
        requests: u64,
        errors: u64,
        sent: u64,
        received: u64,
    ) {
        self.timestamps.push_back(now);
        self.total_requests.push_back(requests);
        self.total_errors.push_back(errors);
        self.bytes_sent.push_back(sent);
        self.bytes_received.push_back(received);
        self.expected.push_back(expected);
        self.evict(now);
    }

    /// Remove entries older than the window.
    fn evict(&mut self, now: Instant) {
        let cutoff = now - self.window_duration;
        while let Some(&ts) = self.timestamps.front() {
            if ts >= cutoff {
                break;
            }
            self.covered_since = ts;
            self.timestamps.pop_front();
            self.total_requests.pop_front();
            self.total_errors.pop_front();
            self.bytes_sent.pop_front();
            self.bytes_received.pop_front();
            self.expected.pop_front();
        }
    }

    /// Smoothed requests-per-second over the window.
    ///
    /// Each entry's request count covers the interval *ending* at its
    /// timestamp, so the first interval starts before the first timestamp.
    fn request_rate(&self) -> f64 {
        let Some(last) = self.timestamps.back() else {
            return 0.0;
        };
        let span = last.saturating_duration_since(self.covered_since);
        self.total_requests.iter().sum::<u64>() as f64 / span.as_secs_f64().max(0.001)
    }

    /// Completed requests relative to what the target rates called for while
    /// they were in force, see [`achievement`].
    fn achievement(&self) -> f64 {
        achievement(self.total_requests.iter().sum(), self.expected.iter().sum())
    }
}

/// Ratio of completed to expected requests. 1.0 if none were due.
fn achievement(requests: u64, expected: f64) -> f64 {
    if expected <= 0.0 {
        return 1.0;
    }
    (requests as f64 / expected).min(2.0)
}

/// Snapshot of live progress during a test, emitted each tick.
#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    pub elapsed: Duration,
    pub remaining: Duration,
    pub current_rps: f64,
    pub target_rps: f64,
    pub total_requests: u64,
    pub total_errors: u64,
    pub window: MetricsSummary,
    /// Cumulative histogram buckets from the total aggregate (not just this tick).
    /// Each entry is (upper_bound_seconds, cumulative_count).
    /// Suitable for Prometheus histogram exposition.
    pub latency_buckets: Vec<(f64, u64)>,
    /// Client/server saturation assessment for this tick.
    pub saturation: SaturationInfo,
    /// Total bytes sent across all cores (cumulative).
    pub total_bytes_sent: u64,
    /// Total bytes received across all cores (cumulative).
    pub total_bytes_received: u64,
    /// Protocol-level packet counters (cumulative).
    pub packets: PacketCounterDeltas,
    /// Total timeout completions (cumulative across all cores).
    pub total_timeouts: u64,
    /// Requests never sent because the generator failed (cumulative).
    pub total_generator_errors: u64,
}

/// Standard Prometheus latency bucket boundaries in nanoseconds.
const PROMETHEUS_BUCKET_BOUNDS_NS: &[u64] = &[
    1_000_000,      // 1ms
    5_000_000,      // 5ms
    10_000_000,     // 10ms
    25_000_000,     // 25ms
    50_000_000,     // 50ms
    100_000_000,    // 100ms
    250_000_000,    // 250ms
    500_000_000,    // 500ms
    1_000_000_000,  // 1s
    2_500_000_000,  // 2.5s
    5_000_000_000,  // 5s
    10_000_000_000, // 10s
];

fn histogram_to_prometheus_buckets(hist: &hdrhistogram::Histogram<u64>) -> Vec<(f64, u64)> {
    let mut buckets = Vec::with_capacity(PROMETHEUS_BUCKET_BOUNDS_NS.len() + 1);
    for &bound_ns in PROMETHEUS_BUCKET_BOUNDS_NS {
        let count = hist.count_between(0, bound_ns);
        buckets.push((bound_ns as f64, count));
    }
    // +Inf bucket = total count
    buckets.push((f64::INFINITY, hist.len()));
    buckets
}

/// Orchestrates a load test by distributing rate targets to workers
/// and collecting metrics.
///
/// Runs on its own thread as a synchronous loop, one tick per control interval.
/// Routes commands through the `TimerThreadHandle` and collects metrics
/// from `IoWorkerHandle`s.
pub struct Coordinator {
    rate_controller: Box<dyn RateController>,
    /// I/O worker handles (metrics collection only — commands go via timer thread).
    io_workers: Vec<IoWorkerHandle>,
    /// Timer thread handle (command routing).
    timer_handle: TimerThreadHandle,
    /// Reports when a worker or the timer thread ends.
    thread_events: flume::Receiver<ThreadEvent>,
    /// Worker and timer threads that have not ended yet.
    running_threads: usize,
    /// When to stop waiting for the threads to end. Set once they were told to.
    give_up_at: Option<Instant>,
    /// How long workers wait for outstanding requests after the test.
    drain_timeout: Duration,
    /// Time that threads get to exit beyond that.
    exit_grace: Duration,
    /// Latest (in-flight count, capacity) per worker. Kept outside the
    /// aggregates because a gauge must not be summed over time.
    in_flight: Vec<(u64, u64)>,
    /// Per-tick window aggregate (reset each tick, used by rate controller)
    tick_aggregate: AggregateMetrics,
    /// Running total across the entire test (never reset, used for final results)
    total_aggregate: AggregateMetrics,
    test_duration: Duration,
    control_interval: Duration,
    start_time: Instant,
    /// Optional callback invoked each tick with live progress.
    on_progress: Option<crate::ProgressCallback>,
    /// Receives the measurements of each tick, before `on_progress`.
    on_window: Option<crate::WindowCallback>,
    /// Called when the wait for outstanding requests begins.
    on_drain: Option<Box<dyn FnOnce()>>,
    /// Optional external command channel (from API server, distributed leader, etc.).
    /// Drained each tick; commands converted to TimerCommands and forwarded.
    external_command_rx: Option<flume::Receiver<WorkerCommand>>,
    /// Set to true when an external Stop command is received.
    stopped: bool,
    /// Hold state: when Held, controller.update() is skipped.
    hold_state: netanvil_types::HoldState,
    /// Optional external signal source (pull-based), asked each tick. Must not
    /// block, or nothing could stop the test meanwhile.
    /// Returns `(signal_name, signal_value)` pairs to inject into MetricsSummary.
    external_signal_source: Option<crate::SignalSourceFn>,
    /// Optional pushed signal source (push-based), read each tick.
    /// Pushed signals override polled signals with the same key.
    pushed_signal_source: Option<crate::SignalSourceFn>,
    /// Last-seen timer stats values (for computing per-tick deltas).
    last_timer_dispatched: u64,
    last_timer_dropped: u64,
    /// Stop after this many total requests.
    max_requests: Option<u64>,
    /// Stop if this many requests failed, or could not be generated.
    autostop_threshold: Option<u64>,
    /// Stop if cumulative refused connections exceed this.
    refusestop_threshold: Option<u64>,
    /// Requests scheduled before this time are warmup. They count for the rate
    /// controller, but not for the results. Workers tell the two apart.
    measure_from: Instant,
    /// Timer drops at the end of the warmup, not part of the result.
    warmup_dropped: Option<u64>,
    /// Total rate the timer thread currently follows.
    target_in_force: f64,
    last_tick: Instant,
    /// Requests that the target rates called for since the end of the warmup.
    expected_total: f64,
    /// Requests with a known outcome, including those of the warmup.
    reported_requests: u64,
    /// Stop when cumulative bytes received reaches this.
    target_bytes: Option<u64>,
    /// Sliding window for smoothing reported RPS (not fed to rate controller).
    sliding_window: SlidingWindow,
    /// Previous tick's saturation assessment (for logging transitions).
    last_assessment: SaturationAssessment,
    stall_detector: StallDetector,
    in_flight_limit_warned: bool,
}

/// Upsert signals into a target vec: existing keys are overwritten, new keys are appended.
/// This encodes the signal priority: sources merged later override earlier ones.
fn upsert_signals(target: &mut Vec<(String, f64)>, source: Vec<(String, f64)>) {
    for (name, value) in source {
        if let Some(existing) = target.iter_mut().find(|(k, _)| k == &name) {
            existing.1 = value;
        } else {
            target.push((name, value));
        }
    }
}

/// The number of dispatched requests whose outcome a snapshot reports.
fn outcomes(snapshot: &MetricsSnapshot) -> u64 {
    snapshot.total_requests
        + snapshot.generator_errors
        + snapshot.in_flight_drops
        + snapshot.abandoned_requests
}

/// Give a consumed snapshot back to its worker. Clearing the histograms here
/// keeps that work off the I/O core.
fn recycle(worker: &IoWorkerHandle, mut snapshot: MetricsSnapshot) {
    snapshot.clear_histograms();
    let _ = worker.recycle_tx.send(snapshot);
}

fn exit_result(exit: &ThreadExit) -> Result<()> {
    match exit.error {
        Some(_) => Err(NetAnvilError::Engine(exit.describe())),
        None => Ok(()),
    }
}

impl Coordinator {
    /// `start_time` is the start of the schedule. `thread_events` must report
    /// the exit of every worker and of the timer thread.
    pub fn new(
        rate_controller: Box<dyn RateController>,
        io_workers: Vec<IoWorkerHandle>,
        timer_handle: TimerThreadHandle,
        thread_events: flume::Receiver<ThreadEvent>,
        start_time: Instant,
        test_duration: Duration,
        control_interval: Duration,
    ) -> Self {
        Self {
            rate_controller,
            running_threads: io_workers.len() + 1,
            in_flight: vec![(0, 0); io_workers.len()],
            io_workers,
            timer_handle,
            thread_events,
            give_up_at: None,
            drain_timeout: Duration::ZERO,
            exit_grace: EXIT_GRACE,
            tick_aggregate: AggregateMetrics::new(),
            total_aggregate: AggregateMetrics::new(),
            test_duration,
            control_interval,
            start_time,
            on_progress: None,
            on_window: None,
            on_drain: None,
            external_command_rx: None,
            stopped: false,
            hold_state: netanvil_types::HoldState::Released,
            external_signal_source: None,
            pushed_signal_source: None,
            last_timer_dispatched: 0,
            last_timer_dropped: 0,
            max_requests: None,
            autostop_threshold: None,
            refusestop_threshold: None,
            measure_from: start_time,
            warmup_dropped: None,
            target_in_force: 0.0,
            last_tick: start_time,
            expected_total: 0.0,
            reported_requests: 0,
            target_bytes: None,
            sliding_window: SlidingWindow::new(control_interval * 3, start_time),
            last_assessment: SaturationAssessment::Healthy,
            stall_detector: StallDetector::default(),
            in_flight_limit_warned: false,
        }
    }

    /// Threads get this much longer to exit, because a single step of a worker
    /// may take that long.
    pub fn extend_exit_grace(&mut self, by: Duration) {
        self.exit_grace = EXIT_GRACE + by;
    }

    /// Configure how long workers wait for outstanding requests after the test.
    /// Must match the value given to the workers.
    pub fn set_drain_timeout(&mut self, d: Duration) {
        self.drain_timeout = d;
    }

    /// Configure request count limit.
    pub fn max_requests(&mut self, n: u64) {
        self.max_requests = Some(n);
    }

    /// Configure byte count termination threshold.
    pub fn target_bytes(&mut self, n: u64) {
        self.target_bytes = Some(n);
    }

    /// Configure auto-stop on error count threshold.
    pub fn autostop_threshold(&mut self, n: u64) {
        self.autostop_threshold = Some(n);
    }

    /// Configure auto-stop on refused connection count threshold.
    pub fn refusestop_threshold(&mut self, n: u64) {
        self.refusestop_threshold = Some(n);
    }

    /// Exclude requests scheduled during the first `d` from the results.
    /// Must match what the workers were told.
    pub fn warmup_duration(&mut self, d: Duration) {
        self.measure_from = self.start_time + d;
    }

    /// Set a callback that receives live progress updates each tick.
    pub fn on_progress(&mut self, f: impl FnMut(&ProgressUpdate) + 'static) {
        self.on_progress = Some(Box::new(f));
    }

    /// Set a callback that receives what was measured in each tick, and what was
    /// measured since the end of the warmup.
    pub fn on_window(&mut self, f: impl FnMut(&AggregateMetrics, &AggregateMetrics) + 'static) {
        self.on_window = Some(Box::new(f));
    }

    /// Set a callback for the moment when no more requests are sent.
    pub fn on_drain(&mut self, f: impl FnOnce() + 'static) {
        self.on_drain = Some(Box::new(f));
    }

    /// Set an external command channel. Commands received here are forwarded
    /// to workers each tick. Used by the HTTP control API and distributed leader.
    pub fn set_external_commands(&mut self, rx: flume::Receiver<WorkerCommand>) {
        self.external_command_rx = Some(rx);
    }

    /// Set an external signal source (pull-based), asked each tick. It must
    /// not block.
    /// Returns `(signal_name, value)` pairs injected into MetricsSummary.
    /// Used for server-reported metrics (e.g. proxy load, queue depth).
    pub fn set_external_signal_source(&mut self, f: impl FnMut() -> Vec<(String, f64)> + 'static) {
        self.external_signal_source = Some(Box::new(f));
    }

    /// Configure response signal extraction for PID control.
    /// Aggregated numeric header values are injected into `MetricsSummary::external_signals`.
    pub fn set_response_signal_configs(
        &mut self,
        configs: Vec<netanvil_types::config::ResponseSignalConfig>,
    ) {
        self.tick_aggregate.set_signal_configs(configs.clone());
        self.total_aggregate.set_signal_configs(configs);
    }

    /// Set a pushed signal source, read each tick.
    /// Used for signals pushed via HTTP API (`PUT /signal`).
    /// Pushed signals override polled signals with the same key.
    pub fn set_pushed_signal_source(&mut self, f: impl FnMut() -> Vec<(String, f64)> + 'static) {
        self.pushed_signal_source = Some(Box::new(f));
    }

    /// Run the full coordinator loop. Blocks until the test completes.
    ///
    /// Fails if a worker or the timer thread fails: the remaining threads are
    /// stopped at once, because incomplete measurements would be misleading.
    /// Threads that do not stop at the end are not worth losing everything
    /// for: they are counted in the result.
    pub fn run(&mut self) -> Result<TestResult> {
        let result = self.run_to_completion();
        if let Err(error) = &result {
            tracing::error!(%error, "test failed, stopping all threads");
            self.abort_threads();
            // Further failures are most likely consequences of the first.
            let deadline = *self
                .give_up_at
                .get_or_insert_with(|| Instant::now() + self.exit_grace);
            while self.running_threads > 0 && self.next_thread_exit(deadline).is_some() {}
        }
        self.join_threads();
        result
    }

    fn run_to_completion(&mut self) -> Result<TestResult> {
        // Distribute initial rate
        let initial_rps = match self.hold_state {
            // A command may have arrived before the start.
            netanvil_types::HoldState::Held { rps } => rps,
            netanvil_types::HoldState::Released => self.rate_controller.current_rate(),
        };
        self.distribute_rate(initial_rps);

        tracing::info!(
            initial_rps,
            duration_secs = self.test_duration.as_secs(),
            control_interval_ms = self.control_interval.as_millis() as u64,
            num_workers = self.io_workers.len(),
            "test started"
        );

        // `None` if the end is too far away to be represented.
        let end_time = self.start_time.checked_add(self.test_duration);
        let mut next_tick = self.start_time;
        loop {
            // Keep the cadence, but do not try to catch up on missed ticks.
            let now = Instant::now();
            next_tick += self.control_interval;
            if next_tick <= now {
                next_tick = now + self.control_interval;
            }
            self.watch_threads_until(end_time.map_or(next_tick, |end| next_tick.min(end)))?;
            self.tick();

            if self.is_test_complete() {
                break;
            }
        }

        // Rates refer to the time during which measured requests were sent.
        let warmup = self.measure_from - self.start_time;
        let sending_time = self.start_time.elapsed().min(self.test_duration);
        let measured_time = sending_time.saturating_sub(warmup);
        tracing::info!(
            elapsed_secs = format!("{:.1}", sending_time.as_secs_f64()),
            total_requests = self.total_aggregate.total_requests(),
            total_errors = self.total_aggregate.total_errors(),
            final_rps = format!("{:.1}", self.rate_controller.current_rate()),
            "test completed, waiting for outstanding requests"
        );

        self.stop_workers();
        if let Some(callback) = self.on_drain.take() {
            callback();
        }
        self.await_drain()?;
        if self.running_threads > 0 {
            tracing::error!(count = self.running_threads, "threads did not stop in time");
            // For when they get to it.
            self.abort_threads();
        }
        let result = self.collect_final_metrics(measured_time);
        // A stuck thread has not reported everything.
        if result.generated_nothing() && result.stuck_threads == 0 {
            return Err(NetAnvilError::Engine(format!(
                "no request was sent: the generator failed all {} times",
                result.generator_errors
            )));
        }
        Ok(result)
    }

    /// Sleep until `deadline`, or fail as soon as a thread does.
    fn watch_threads_until(&mut self, deadline: Instant) -> Result<()> {
        if self.warmup_dropped.is_none() && self.measure_from <= deadline {
            self.sleep_watching_threads(self.measure_from)?;
            self.warmup_dropped = Some(self.timer_handle.stats.dropped.load(Ordering::Relaxed));
        }
        self.sleep_watching_threads(deadline)
    }

    fn sleep_watching_threads(&mut self, deadline: Instant) -> Result<()> {
        while let Some(exit) = self.next_thread_exit(deadline) {
            exit_result(&exit)?;
        }
        // Returns early if all threads have ended.
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        Ok(())
    }

    fn abort_threads(&self) {
        let _ = self.timer_handle.command_tx.send(TimerCommand::Abort);
        for worker in &self.io_workers {
            let _ = worker.control_tx.send(WorkerControl::Abort);
        }
    }

    /// Wait until all threads have ended by themselves, or should have.
    fn await_drain(&mut self) -> Result<()> {
        let deadline = Instant::now() + self.drain_timeout + self.exit_grace;
        self.give_up_at = Some(deadline);
        while self.running_threads > 0 {
            let Some(exit) = self.next_thread_exit(deadline) else {
                break;
            };
            exit_result(&exit)?;
        }
        Ok(())
    }

    /// The next thread that ends before `deadline`, however it ended.
    fn next_thread_exit(&mut self, deadline: Instant) -> Option<ThreadExit> {
        loop {
            match self.thread_events.recv_deadline(deadline) {
                Ok(ThreadEvent::WorkerReady) => {}
                Ok(ThreadEvent::Exited(exit)) => {
                    self.running_threads = self.running_threads.saturating_sub(1);
                    return Some(exit);
                }
                Err(_) => return None,
            }
        }
    }

    /// Join the threads if all have ended. One that is stuck is left behind: it
    /// owns everything it uses, and waiting for it would block forever.
    fn join_threads(&mut self) {
        if self.running_threads > 0 {
            tracing::error!(count = self.running_threads, "leaving stuck threads behind");
            // Dropping the handles keeps track of them.
            return;
        }
        let workers = self.io_workers.iter_mut().map(|w| &mut w.thread);
        for thread in workers.chain([&mut self.timer_handle.thread]) {
            if let Some(handle) = thread.take() {
                // Panics were already reported through `thread_events`.
                let _ = handle.join();
            }
        }
    }

    /// Single control loop iteration.
    ///
    /// Public so a future DistributedCoordinator can call this and also
    /// forward metrics/decisions over the network.
    pub fn tick(&mut self) -> RateDecision {
        // Drain external commands (from API server, distributed leader, etc.)
        // Collect into a Vec first to avoid borrow conflict with &mut self.
        let commands: Vec<_> = self
            .external_command_rx
            .as_ref()
            .map(|rx| {
                let mut cmds = Vec::new();
                while let Ok(cmd) = rx.try_recv() {
                    cmds.push(cmd);
                }
                cmds
            })
            .unwrap_or_default();
        for cmd in commands {
            self.handle_external_command(cmd);
        }

        // Collect metrics from all I/O workers
        self.tick_aggregate.reset();
        let mut reported = false;
        for (worker, in_flight) in self.io_workers.iter().zip(&mut self.in_flight) {
            while let Ok(snapshot) = worker.metrics_rx.try_recv() {
                self.tick_aggregate.merge(&snapshot);
                if !snapshot.warmup {
                    self.total_aggregate.merge(&snapshot);
                }
                *in_flight = (snapshot.in_flight_count, snapshot.in_flight_capacity);
                self.reported_requests += outcomes(&snapshot);
                reported = true;
                recycle(worker, snapshot);
            }
        }

        // Rate controller computes new target from the recent window
        let mut summary = self.tick_aggregate.to_summary();
        summary.in_flight = reported.then(|| self.in_flight.iter().map(|(count, _)| count).sum());

        // Inject external signals from pull, push, and response header sources.
        // Response signals are already in summary.external_signals from to_summary().
        // Polled signals are added next; pushed signals override any with the same key.
        if let Some(ref mut source) = self.external_signal_source {
            upsert_signals(&mut summary.external_signals, source());
        }
        if let Some(ref mut source) = self.pushed_signal_source {
            upsert_signals(&mut summary.external_signals, source());
        }
        if !summary.external_signals.is_empty() {
            tracing::info!(signals = ?summary.external_signals, "external signals for rate controller");
        }

        let decision = match self.hold_state {
            netanvil_types::HoldState::Held { rps } => {
                // Skip controller.update() — controller state is frozen.
                RateDecision { target_rps: rps }
            }
            netanvil_types::HoldState::Released => self.rate_controller.update(&summary),
        };

        // Push this tick's counters into the sliding window for
        // smoothed RPS reporting (API / Prometheus / CLI). What was due follows
        // from the target of the past interval, not from the new decision.
        let now = Instant::now();
        let expected_since = |from: Instant| {
            // Nothing is due after the end, even if this tick is late.
            let end = self.start_time.checked_add(self.test_duration);
            let until = end.map_or(now, |end| now.min(end));
            self.target_in_force * until.saturating_duration_since(from).as_secs_f64()
        };
        let expected = expected_since(self.last_tick);
        self.expected_total += expected_since(self.last_tick.max(self.measure_from));
        self.last_tick = now;
        self.sliding_window.push(
            now,
            expected,
            summary.total_requests,
            summary.total_errors,
            summary.bytes_sent,
            summary.bytes_received,
        );
        let smoothed_rps = self.sliding_window.request_rate();

        tracing::info!(
            tick_requests = summary.total_requests,
            total_requests = self.total_aggregate.total_requests(),
            smoothed_rps,
            target_rps = decision.target_rps,
            error_rate = format!("{:.4}", summary.error_rate),
            p99_ms = format!(
                "{:.2}",
                summary.latency_p99_ns.unwrap_or(0) as f64 / 1_000_000.0
            ),
            "coordinator tick"
        );

        let saturation = self.compute_saturation(expected);

        // Distribute to workers via timer thread
        self.distribute_rate(decision.target_rps);

        if let Some(callback) = &mut self.on_window {
            callback(&self.tick_aggregate, &self.total_aggregate);
        }

        // Emit progress update
        if let Some(ref mut callback) = self.on_progress {
            let elapsed = self.start_time.elapsed();
            let buckets = histogram_to_prometheus_buckets(self.total_aggregate.histogram());
            let update = ProgressUpdate {
                elapsed,
                remaining: self.test_duration.saturating_sub(elapsed),
                current_rps: smoothed_rps,
                target_rps: decision.target_rps,
                total_requests: self.total_aggregate.total_requests(),
                total_errors: self.total_aggregate.total_errors(),
                window: summary,
                latency_buckets: buckets,
                saturation,
                total_bytes_sent: self.total_aggregate.bytes_sent(),
                total_bytes_received: self.total_aggregate.bytes_received(),
                packets: self.total_aggregate.packet_counters(),
                total_timeouts: self.total_aggregate.timeout_count(),
                total_generator_errors: self.total_aggregate.generator_errors(),
            };
            callback(&update);
        }

        decision
    }

    /// Get current aggregate metrics (for distributed layer to forward).
    pub fn aggregate_metrics(&self) -> &AggregateMetrics {
        &self.total_aggregate
    }

    pub(crate) fn handle_external_command(&mut self, cmd: WorkerCommand) {
        if let WorkerCommand::UpdateRate(rps)
        | WorkerCommand::Hold(netanvil_types::HoldCommand::Hold(rps)) = cmd
        {
            if !is_valid_rate(rps) {
                tracing::warn!(rps, "ignoring command with invalid request rate");
                return;
            }
        }
        let timer_cmd = match cmd {
            WorkerCommand::UpdateRate(rps) => {
                // Deprecated: translate to hold semantics.
                tracing::warn!(rps, "UpdateRate is deprecated, use Hold instead");
                self.hold_state = netanvil_types::HoldState::Held { rps };
                Some(TimerCommand::UpdateRate(rps))
            }
            WorkerCommand::UpdateTargets(targets) => Some(TimerCommand::UpdateTargets(targets)),
            WorkerCommand::UpdateMetadata(headers) => Some(TimerCommand::UpdateMetadata(headers)),
            WorkerCommand::Stop => {
                self.stopped = true;
                for worker in &self.io_workers {
                    let _ = worker.control_tx.send(WorkerControl::AbandonQueued);
                }
                Some(TimerCommand::Stop)
            }
            WorkerCommand::Hold(hold_cmd) => {
                match hold_cmd {
                    netanvil_types::HoldCommand::Hold(rps) => {
                        tracing::info!(rps, "rate hold engaged");
                        self.hold_state = netanvil_types::HoldState::Held { rps };
                    }
                    netanvil_types::HoldCommand::Release => {
                        if let netanvil_types::HoldState::Held { rps } = self.hold_state {
                            tracing::info!(rps, "rate hold released, resuming controller");
                            self.rate_controller.resume_from(rps);
                        }
                        self.hold_state = netanvil_types::HoldState::Released;
                    }
                }
                None
            }
            WorkerCommand::ControllerUpdate {
                action,
                params,
                response_tx,
            } => {
                let result = self.rate_controller.apply_update(&action, &params);
                let _ = response_tx.send(result);
                None
            }
            WorkerCommand::ControllerInfo { response_tx } => {
                let info = self.rate_controller.controller_info();
                let view = netanvil_types::ControllerView {
                    info,
                    held: matches!(self.hold_state, netanvil_types::HoldState::Held { .. }),
                    held_rps: match self.hold_state {
                        netanvil_types::HoldState::Held { rps } => Some(rps),
                        netanvil_types::HoldState::Released => None,
                    },
                };
                let _ = response_tx.send(view);
                None
            }
        };
        if let Some(cmd) = timer_cmd {
            let _ = self.timer_handle.command_tx.send(cmd);
        }
    }

    /// Send total rate to timer thread — it distributes to schedulers internally.
    fn distribute_rate(&mut self, total_rps: f64) {
        self.target_in_force = total_rps;
        let _ = self
            .timer_handle
            .command_tx
            .send(TimerCommand::UpdateRate(total_rps));
    }

    fn stop_workers(&self) {
        let _ = self.timer_handle.command_tx.send(TimerCommand::Stop);
    }

    /// Assess the load since the previous tick, of which `expected` requests
    /// were due.
    fn compute_saturation(&mut self, expected: f64) -> SaturationInfo {
        let now = self.last_tick;
        let dispatched = self.timer_handle.stats.dispatched.load(Ordering::Relaxed);
        let dropped = self.timer_handle.stats.dropped.load(Ordering::Relaxed);
        let mut load = Load {
            expected,
            dispatched: dispatched - self.last_timer_dispatched,
            dropped: dropped - self.last_timer_dropped,
            in_flight: self.in_flight.iter().map(|(count, _)| count).sum(),
            in_flight_capacity: self.in_flight.iter().map(|(_, capacity)| capacity).sum(),
            stalled: false,
            client_stuck: false,
        };
        let service = self.total_aggregate.service_time_histogram();
        load.stalled = self.stall_detector.is_stalled(
            now,
            &load,
            &self.tick_aggregate,
            Duration::from_nanos(service.value_at_quantile(0.99)),
            // Workers report twice per tick.
            self.control_interval / 2,
        );
        self.last_timer_dispatched = dispatched;
        self.last_timer_dropped = dropped;

        let info = SaturationInfo {
            rate_achievement: self.sliding_window.achievement(),
            ..saturation::assess(&load, &self.tick_aggregate)
        };
        if info.assessment != self.last_assessment {
            if info.assessment == SaturationAssessment::Healthy {
                tracing::info!(
                    previous = ?self.last_assessment,
                    rate_achievement = info.rate_achievement,
                    "saturation recovered"
                );
            } else {
                tracing::warn!(
                    assessment = ?info.assessment,
                    server_signals = ?info.server_signals,
                    previous = ?self.last_assessment,
                    backpressure_ratio = info.backpressure_ratio,
                    scheduling_delay_mean_ns = info.scheduling_delay_mean_ns,
                    rate_achievement = info.rate_achievement,
                    in_flight_drops = info.in_flight_drops,
                    errors = self.tick_aggregate.total_errors(),
                    "saturation detected"
                );
            }
            self.last_assessment = info.assessment;
        }
        self.warn_about_in_flight_limit(&info);
        info
    }

    /// Once per test, because this is probably a matter of configuration.
    fn warn_about_in_flight_limit(&mut self, info: &SaturationInfo) {
        if self.in_flight_limit_warned || !info.only_in_flight_limit() {
            return;
        }
        self.in_flight_limit_warned = true;
        tracing::warn!(
            limit = info.in_flight_capacity,
            not_sent = info.in_flight_drops,
            "in-flight limit reached, requests are not sent; if the server is \
             just slow, raise the limit with --max-in-flight"
        );
    }

    fn is_test_complete(&self) -> bool {
        if self.stopped {
            return true;
        }
        if self.start_time.elapsed() >= self.test_duration {
            return true;
        }
        if let Some(max) = self.max_requests {
            if self.total_aggregate.total_requests() >= max {
                return true;
            }
        }
        if let Some(threshold) = self.autostop_threshold {
            let generator_errors = self.total_aggregate.generator_errors();
            if self.total_aggregate.total_errors() + generator_errors >= threshold {
                tracing::warn!(
                    errors = self.total_aggregate.total_errors(),
                    generator_errors,
                    threshold,
                    "autostop: error threshold exceeded"
                );
                return true;
            }
        }
        if let Some(threshold) = self.refusestop_threshold {
            if self.total_aggregate.total_errors() >= threshold {
                tracing::warn!(
                    errors = self.total_aggregate.total_errors(),
                    threshold,
                    "refusestop: refused connection threshold exceeded"
                );
                return true;
            }
        }
        if let Some(target) = self.target_bytes {
            if self.total_aggregate.bytes_received() >= target {
                tracing::info!(
                    bytes = self.total_aggregate.bytes_received(),
                    target,
                    "target bytes reached"
                );
                return true;
            }
        }
        false
    }

    /// Compute the final result, after the workers have ended.
    fn collect_final_metrics(&mut self, measured_time: Duration) -> TestResult {
        for (worker, in_flight) in self.io_workers.iter().zip(&mut self.in_flight) {
            while let Ok(snapshot) = worker.metrics_rx.try_recv() {
                if !snapshot.warmup {
                    self.total_aggregate.merge(&snapshot);
                }
                *in_flight = (snapshot.in_flight_count, snapshot.in_flight_capacity);
                self.reported_requests += outcomes(&snapshot);
            }
        }
        let mut abandoned_requests = self.total_aggregate.abandoned_requests();
        if self.running_threads > 0 {
            // Threads that are stuck do not report what they abandon.
            let dispatched = self.timer_handle.stats.dispatched.load(Ordering::Relaxed);
            abandoned_requests += dispatched.saturating_sub(self.reported_requests);
        }

        let total_requests = self.total_aggregate.total_requests();
        let dropped = self.timer_handle.stats.dropped.load(Ordering::Relaxed);
        // The warmup may have been all there was.
        let warmup_dropped = self.warmup_dropped.unwrap_or(dropped);
        let load = Load {
            expected: self.expected_total,
            dispatched: total_requests
                + self.total_aggregate.in_flight_drops()
                + abandoned_requests,
            dropped: dropped - warmup_dropped,
            in_flight: self.in_flight.iter().map(|(count, _)| count).sum(),
            in_flight_capacity: self.in_flight.iter().map(|(_, capacity)| capacity).sum(),
            // What was never answered has been abandoned by now.
            stalled: false,
            client_stuck: self.running_threads > 0,
        };
        let saturation = SaturationInfo {
            rate_achievement: achievement(total_requests, self.expected_total),
            ..saturation::assess(&load, &self.total_aggregate)
        };
        self.warn_about_in_flight_limit(&saturation);
        let hist = self.total_aggregate.histogram();

        let bytes_sent = self.total_aggregate.bytes_sent();
        let bytes_received = self.total_aggregate.bytes_received();
        let secs = measured_time.as_secs_f64().max(0.001);
        let service = self.total_aggregate.service_time_histogram();
        let packets = self.total_aggregate.packet_counters();

        TestResult {
            total_requests,
            total_errors: self.total_aggregate.total_errors(),
            generator_errors: self.total_aggregate.generator_errors(),
            duration: measured_time,
            latency_p50: Duration::from_nanos(hist.value_at_quantile(0.50)),
            latency_p90: Duration::from_nanos(hist.value_at_quantile(0.90)),
            latency_p99: Duration::from_nanos(hist.value_at_quantile(0.99)),
            latency_max: Duration::from_nanos(hist.max()),
            latency_overflow_count: self.total_aggregate.latency_overflow_count(),
            service_time_p50: Duration::from_nanos(service.value_at_quantile(0.50)),
            service_time_p90: Duration::from_nanos(service.value_at_quantile(0.90)),
            service_time_p99: Duration::from_nanos(service.value_at_quantile(0.99)),
            service_time_max: Duration::from_nanos(service.max()),
            timeouts: self.total_aggregate.timeout_count(),
            abandoned_requests,
            packets_sent: packets.sent,
            packets_received: packets.received,
            packets_lost: packets.lost,
            packets_given_up: packets.given_up,
            packet_loss: packets.loss(),
            request_rate: total_requests as f64 / secs,
            error_rate: if total_requests > 0 {
                self.total_aggregate.total_errors() as f64 / total_requests as f64
            } else {
                0.0
            },
            total_bytes_sent: bytes_sent,
            total_bytes_received: bytes_received,
            throughput_send_mbps: bytes_sent as f64 * 8.0 / secs / 1_000_000.0,
            throughput_recv_mbps: bytes_received as f64 * 8.0 / secs / 1_000_000.0,
            stuck_threads: self.running_threads,
            saturation,
            histograms: LatencyHistograms {
                response_time: hist.clone(),
                service_time: service.clone(),
            },
        }
    }
}
