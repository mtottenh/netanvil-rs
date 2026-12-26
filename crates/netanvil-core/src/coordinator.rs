use std::time::{Duration, Instant};

use netanvil_metrics::{AggregateMetrics, LatencyBuckets};
use netanvil_types::text::printable;
use netanvil_types::{
    Counts, FailureKind, FirstErrors, HoldCommand, MetricsSnapshot, MetricsSummary, NetAnvilError,
    RateController, RateDecision, Result, SaturationInfo, REQUEST_FAILED,
};

use crate::command::{TimerCommand, WorkerCommand, WorkerControl};
use crate::control_loop::{ControlLoop, Holds, Signals};
use crate::handle::{IoWorkerHandle, ThreadEvent};
use crate::limits::{next_in_cadence, Limits};
pub use crate::progress::ProgressUpdate;
use crate::result::TestResult;
use crate::saturation::SaturationDetector;
use crate::scheduler::is_valid_rate;
use crate::threads::Threads;
use crate::timer_thread::{SendPermit, TimerThreadHandle};
use crate::workers::{WorkersObserver, WorkersWatch};

/// How often to compare the counts with the limits, if there are any. Workers tell
/// them as often.
pub(crate) const LIMIT_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// A test takes longer than planned if its last request was sent late by more
/// than this part of it. Every request is a bit late, and counting that would
/// make each rate slightly lower than the one asked for.
const NEGLIGIBLE_PART: u32 = 1000;

/// Orchestrates a load test by distributing rate targets to workers
/// and collecting metrics.
///
/// Runs on its own thread as a synchronous loop, one tick per control interval.
/// Routes commands through the `TimerThreadHandle` and collects metrics
/// from `IoWorkerHandle`s.
pub struct Coordinator {
    control: ControlLoop,
    holds: Holds,
    signals: Signals,
    limits: Limits,
    /// How many requests may be sent, if that is limited.
    permit: Option<SendPermit>,
    saturation: SaturationDetector,
    threads: Threads,
    /// I/O worker handles (metrics collection only — commands go via timer thread).
    io_workers: Vec<IoWorkerHandle>,
    /// Timer thread handle (command routing).
    timer_handle: TimerThreadHandle,
    /// How long workers wait for outstanding requests after the test.
    drain_timeout: Duration,
    /// Everything measured since the last tick. The total and the rate controller
    /// get it with the tick, because merging histograms takes long.
    tick_aggregate: AggregateMetrics,
    /// The same for the warmup, which only the rate controller gets.
    tick_warmup: AggregateMetrics,
    /// What each worker has counted since the end of the warmup, for the limits.
    worker_counts: Vec<Counts>,
    /// The kinds of errors that the log has a message of.
    logged_errors: Vec<FailureKind>,
    /// Whether a worker has reported since the last tick.
    reported: bool,
    /// Everything since the end of the warmup, for the results.
    total_aggregate: AggregateMetrics,
    /// Requests of which a worker has reported the outcome, without those of the
    /// warmup.
    reported_requests: u64,
    test_duration: Duration,
    control_interval: Duration,
    start_time: Instant,
    /// Requests scheduled before this time are warmup. They count for the rate
    /// controller, but not for the results. Workers tell the two apart.
    measure_from: Instant,
    warmup_ended: bool,
    /// Optional callback invoked each tick with live progress.
    on_progress: Option<crate::ProgressCallback>,
    /// Receives the measurements of each tick, before `on_progress`.
    on_window: Option<crate::WindowCallback>,
    /// Adds up what each worker does, if somebody wants to know.
    workers_watch: Option<WorkersWatch>,
    /// Called when the wait for outstanding requests begins.
    on_drain: Option<Box<dyn FnOnce()>>,
    /// Commands from outside (API server, distributed leader), carried out each
    /// tick.
    external_command_rx: Option<flume::Receiver<WorkerCommand>>,
    /// When an external Stop command was carried out.
    stopped: Option<Instant>,
    /// Whether that was before the end of the load, so that some is missing.
    cut_off: bool,
}

/// Why requests have failed, with the time in seconds since `start`.
fn first_errors(metrics: &AggregateMetrics, start: Instant) -> FirstErrors<f64> {
    let since_start = |at: Instant| at.saturating_duration_since(start).as_secs_f64();
    metrics.first_errors().at(since_start)
}

/// The number of dispatched requests whose outcome a snapshot reports.
fn outcomes(snapshot: &MetricsSnapshot) -> u64 {
    let counts = &snapshot.counts;
    counts.requests + counts.generator_errors + counts.in_flight_drops + snapshot.abandoned_requests
}

/// Give a consumed snapshot back to its worker. Clearing the histograms here
/// keeps that work off the I/O core.
fn recycle(worker: &IoWorkerHandle, mut snapshot: MetricsSnapshot) {
    snapshot.clear_histograms();
    let _ = worker.recycle_tx.send(snapshot);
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
        let mut control = ControlLoop::default();
        control.start(rate_controller);
        let num_workers = io_workers.len();
        let mut saturation =
            SaturationDetector::new(num_workers, start_time, test_duration, control_interval);
        saturation.set_cpus(io_workers.iter().map(|w| w.cpu.map(|cpu| cpu.0)).collect());
        Self {
            control,
            holds: Holds::default(),
            signals: Signals::default(),
            limits: Limits::default(),
            permit: None,
            saturation,
            threads: Threads::new(thread_events, num_workers + 1),
            io_workers,
            timer_handle,
            drain_timeout: Duration::ZERO,
            tick_aggregate: AggregateMetrics::new(),
            tick_warmup: AggregateMetrics::new(),
            worker_counts: vec![Counts::default(); num_workers],
            logged_errors: Vec::new(),
            reported: false,
            total_aggregate: AggregateMetrics::new(),
            reported_requests: 0,
            test_duration,
            control_interval,
            start_time,
            measure_from: start_time,
            warmup_ended: false,
            on_progress: None,
            on_window: None,
            workers_watch: None,
            on_drain: None,
            external_command_rx: None,
            stopped: None,
            cut_off: false,
        }
    }

    /// Threads get this much longer to exit, because a single step of a worker
    /// may take that long.
    pub fn extend_exit_grace(&mut self, by: Duration) {
        self.threads.extend_exit_grace(by);
    }

    /// Configure how long workers wait for outstanding requests after the test.
    /// Must match the value given to the workers.
    pub fn set_drain_timeout(&mut self, d: Duration) {
        self.drain_timeout = d;
    }

    /// End the test early if one of these is reached.
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }

    /// The permit that the timer thread follows. A limit for the number of
    /// requests needs one, or the test only ends when there are too many.
    pub fn set_send_permit(&mut self, permit: SendPermit) {
        self.permit = Some(permit);
    }

    /// Exclude requests scheduled during the first `d` from the results.
    /// Must match what the workers were told, and come before the timer starts.
    pub fn warmup_duration(&mut self, d: Duration) {
        self.measure_from = self.start_time + d;
        self.saturation.measure_from(self.measure_from);
        self.timer_handle.stats.measure_from(self.measure_from);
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

    /// Set an observer that is told what each worker did in each tick.
    pub fn watch_workers(&mut self, observer: Box<dyn WorkersObserver>) {
        let num_workers = self.io_workers.len();
        self.workers_watch = Some(WorkersWatch::new(observer, num_workers, self.start_time));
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
        self.signals.polled = Some(Box::new(f));
    }

    /// Configure response signal extraction for PID control.
    /// Aggregated numeric header values are injected into `MetricsSummary::external_signals`.
    pub fn set_response_signal_configs(
        &mut self,
        configs: Vec<netanvil_types::config::ResponseSignalConfig>,
    ) {
        self.tick_aggregate.set_signal_configs(configs);
    }

    /// Set a pushed signal source, read each tick.
    /// Used for signals pushed via HTTP API (`PUT /signal`).
    /// Pushed signals override polled signals with the same key.
    pub fn set_pushed_signal_source(&mut self, f: impl FnMut() -> Vec<(String, f64)> + 'static) {
        self.signals.pushed = Some(Box::new(f));
    }

    /// Run the full coordinator loop. Blocks until the test completes.
    ///
    /// Fails if a worker or the timer thread fails: the remaining threads are
    /// stopped at once, because incomplete measurements would be misleading.
    /// Threads that do not stop at the end are not worth losing everything for:
    /// the result says that it is incomplete.
    pub fn run(&mut self) -> Result<TestResult> {
        let result = self.run_to_completion();
        if let Err(error) = &result {
            // Which can be in the words of a plugin.
            let error = error.to_string();
            tracing::error!(error = %printable(&error), "test failed, stopping all threads");
            abort(&self.timer_handle, &self.io_workers);
            self.threads.await_abort();
        }
        let workers = self.io_workers.iter_mut().map(|w| &mut w.thread);
        self.threads
            .join(workers.chain([&mut self.timer_handle.thread]));
        result
    }

    /// The rate that applies from the start, including the commands so far.
    pub(crate) fn initial_rate(&mut self) -> f64 {
        self.control.update(None)
    }

    fn run_to_completion(&mut self) -> Result<TestResult> {
        let initial_rps = self.initial_rate();
        self.saturation.start(initial_rps);
        self.set_rate(initial_rps, self.start_time);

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
        let ended_by_limit = loop {
            // Keep the cadence, but do not try to catch up on missed ticks.
            let now = netanvil_clock::now();
            next_tick += self.control_interval;
            if next_tick <= now {
                next_tick = now + self.control_interval;
            }
            let limit_reached =
                self.wait_until(end_time.map_or(next_tick, |end| next_tick.min(end)))?;
            self.tick();

            let limit_reached = limit_reached || self.limits_reached();
            if limit_reached || netanvil_clock::since(self.start_time) >= self.test_duration {
                // Too late to have cut anything off.
                self.stopped = None;
                self.cut_off = false;
                break limit_reached;
            }
            if self.stopped.is_some() {
                break false;
            }
        };

        // Rates refer to the time during which measured requests were sent.
        // After a stop command, the timer has not sent any since it was handled.
        let stopped_at = self.stopped.unwrap_or_else(netanvil_clock::now);
        tracing::info!(
            elapsed_secs = format!("{:.1}", self.sending_time(stopped_at).as_secs_f64()),
            total_requests = self.total_aggregate.total_requests(),
            total_errors = self.total_aggregate.total_errors(),
            final_rps = format!("{:.1}", self.control.rate()),
            "test completed, waiting for outstanding requests"
        );

        let _ = self
            .timer_handle
            .command_tx
            .send(TimerCommand::Stop { at: stopped_at });
        if let Some(callback) = self.on_drain.take() {
            callback();
        }
        self.threads.expect_end(self.drain_timeout);
        if ended_by_limit {
            // The last tick only knew the snapshots so far. The workers send
            // another one when they hear of the end.
            self.saturation.stop(stopped_at);
            self.await_end(Some(netanvil_clock::now() + LIMIT_CHECK_INTERVAL))?;
            self.show_end_of_sending();
        }
        self.await_end(None)?;
        let stuck = self.threads.running();
        if stuck > 0 {
            tracing::error!(count = stuck, "threads did not stop in time");
            // For when they get to it.
            abort(&self.timer_handle, &self.io_workers);
        }
        self.collect();
        self.log_first_errors();
        self.total_aggregate.merge_aggregate(&self.tick_aggregate);
        let stats = &self.timer_handle.stats;
        // Threads that are stuck do not report what they abandon. After an immediate
        // stop, a worker can also end before the timer thread sends its last requests.
        let dispatched = stats.total_measured().dispatched;
        let unreported = dispatched.saturating_sub(self.reported_requests);
        self.total_aggregate.add_abandoned(unreported);
        let total = &self.total_aggregate;
        let saturation = self.saturation.finish(total, stats, stuck > 0);
        // Only now have the workers reported all starts.
        let warmup = self.measure_from - self.start_time;
        let measured_time = self.sending_time(stopped_at).saturating_sub(warmup);
        let incomplete = self.what_is_missing();
        let total = &self.total_aggregate;
        let mut result = TestResult::new(
            total,
            measured_time,
            self.io_workers.len(),
            saturation,
            stuck,
            incomplete,
        );
        let last_sent = total.last_start().unwrap_or(self.measure_from);
        result.last_sent = last_sent.saturating_duration_since(self.measure_from);
        result.rate_warnings = self.control.warnings();
        let held = self.holds.note(self.sending_time(stopped_at));
        result.rate_warnings.extend(held);
        result.first_errors = first_errors(total, self.start_time);
        // A stuck thread has not reported everything.
        if result.generated_nothing() && stuck == 0 {
            return Err(NetAnvilError::Engine(format!(
                "no request was sent: the generator failed all {} times",
                result.generator_errors
            )));
        }
        Ok(result)
    }

    /// Wait for the threads to end, or until `pause` if that is before.
    fn await_end(&mut self, pause: Option<Instant>) -> Result<()> {
        let (timer, workers) = (&self.timer_handle, &self.io_workers);
        let commands = self.external_command_rx.as_ref();
        self.threads.await_end(pause, commands, |command| {
            // It is too late for all others.
            let stop_now = matches!(command, WorkerCommand::StopNow);
            if stop_now {
                tracing::info!("not waiting for outstanding requests any longer");
                abort(timer, workers);
            }
            stop_now
        })
    }

    /// How long requests were sent, including the warmup: until `stopped_at`, or
    /// until one more would have been due if no more were allowed. A worker that
    /// was behind has sent the rest after that.
    fn sending_time(&self, stopped_at: Instant) -> Duration {
        let since_start = |time: Instant| time.saturating_duration_since(self.start_time);
        let end = self.used_up_since().unwrap_or(stopped_at);
        let planned = since_start(end).min(self.test_duration);
        match self.total_aggregate.last_start().map(since_start) {
            Some(last) if last > planned + planned / NEGLIGIBLE_PART => last,
            _ => planned,
        }
    }

    fn what_is_missing(&mut self) -> Option<String> {
        let mut missing = Vec::new();
        if self.cut_off {
            missing.push("the test was stopped before its end".into());
        }
        let stuck = self.threads.running();
        if stuck > 0 {
            missing.push(format!(
                "{stuck} threads did not stop, maybe because a plugin call does not return, so \
                 what became of their last requests is not known"
            ));
        }
        let lost = self.total_aggregate.counts().event_log_drops;
        if lost > 0 {
            missing.push(format!("{lost} requests are missing in the event log"));
        }
        missing.extend(self.control.finish().err());
        (!missing.is_empty()).then(|| missing.join("; "))
    }

    /// Wait for the next tick, or fail as soon as a thread does. Meanwhile,
    /// commands and the schedule of the rate controller take effect. Returns
    /// early with true if a limit is reached, and with false if a command has
    /// stopped the test.
    fn wait_until(&mut self, deadline: Instant) -> Result<bool> {
        loop {
            let mut wake_at = deadline;
            if !self.limits.is_empty() {
                let first = self.start_time + LIMIT_CHECK_INTERVAL;
                wake_at = wake_at.min(next_in_cadence(
                    first,
                    LIMIT_CHECK_INTERVAL,
                    netanvil_clock::now(),
                ));
            }
            if !self.warmup_ended {
                wake_at = wake_at.min(self.measure_from);
            }
            if let Some(time) = self.control.until_next_change() {
                // None if it is too far away to be represented.
                let change = netanvil_clock::now().checked_add(time);
                wake_at = change.map_or(wake_at, |change| wake_at.min(change));
            }
            let commands = self.external_command_rx.as_ref();
            match self.threads.sleep_until(wake_at, commands)? {
                Some(Ok(command)) => {
                    self.handle_external_command(command);
                    if self.stopped.is_some() {
                        return Ok(false);
                    }
                }
                Some(Err(_)) => self.external_command_rx = None,
                None => {}
            }
            self.change_rate();
            let now = netanvil_clock::now();
            if !self.warmup_ended && self.measure_from <= now {
                self.warmup_ended = true;
                self.saturation.end_warmup();
            }
            if now >= deadline {
                return Ok(false);
            }
            self.collect();
            if self.limits_reached() {
                return Ok(true);
            }
        }
    }

    fn used_up_since(&self) -> Option<Instant> {
        self.permit.as_ref().and_then(SendPermit::used_up_since)
    }

    fn limits_reached(&self) -> bool {
        let mut sum = Counts::default();
        self.worker_counts.iter().for_each(|counts| sum += *counts);
        self.limits.reached(&sum)
    }

    /// Take what the workers have reported.
    fn collect(&mut self) {
        for (i, worker) in self.io_workers.iter().enumerate() {
            while let Ok(snapshot) = worker.metrics_rx.try_recv() {
                match snapshot.warmup {
                    true => self.tick_warmup.merge(&snapshot),
                    false => {
                        self.tick_aggregate.merge(&snapshot);
                        self.reported_requests += outcomes(&snapshot);
                    }
                }
                if let Some(watch) = &mut self.workers_watch {
                    watch.add(i, &snapshot, &self.saturation);
                }
                self.saturation.observe(i, &snapshot);
                self.reported = true;
                recycle(worker, snapshot);
            }
            if let Some(counts) = worker.counts_rx.try_iter().last() {
                self.worker_counts[i] = counts;
            }
        }
        self.saturation.pause(self.used_up_since());
    }

    /// Single control loop iteration.
    pub fn tick(&mut self) -> RateDecision {
        let commands: Vec<_> = match &self.external_command_rx {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        };
        for command in commands {
            self.handle_external_command(command);
        }

        let summary = self.end_window();

        // What was due follows from the target of the past interval, not from
        // the new decision.
        let target_rps = self.control.update(Some(&summary));
        let now = netanvil_clock::now();
        let saturation = self.saturation.tick(
            now,
            &self.tick_aggregate,
            &self.total_aggregate,
            &self.timer_handle.stats,
            target_rps,
        );
        self.set_rate(target_rps, now);
        self.show(now, summary, saturation, target_rps);

        RateDecision { target_rps }
    }

    /// Like a tick, but the rate does not matter any more.
    fn show_end_of_sending(&mut self) {
        let summary = self.end_window();
        let now = netanvil_clock::now();
        let saturation = self.saturation.tick(
            now,
            &self.tick_aggregate,
            &self.total_aggregate,
            &self.timer_handle.stats,
            self.saturation.target,
        );
        self.show(now, summary, saturation, self.control.rate());
    }

    /// Collect what was measured since the last window ended.
    fn end_window(&mut self) -> MetricsSummary {
        self.collect();
        self.total_aggregate.merge_aggregate(&self.tick_aggregate);
        self.tick_aggregate.merge_aggregate(&self.tick_warmup);
        self.tick_warmup.reset();
        self.log_first_errors();
        let mut summary = self.tick_aggregate.to_summary();
        let reported = std::mem::take(&mut self.reported);
        summary.in_flight = reported.then(|| self.saturation.in_flight());
        self.signals.add_to(&mut summary);
        summary
    }

    /// Say why requests fail, once for each kind of error.
    fn log_first_errors(&mut self) {
        for error in self.tick_aggregate.first_errors().list() {
            let kind = error.outcome;
            // The collectors see to that, as nothing is sent.
            if kind == FailureKind::GeneratorError || self.logged_errors.contains(&kind) {
                continue;
            }
            self.logged_errors.push(kind);
            tracing::warn!(kind = kind.name(), "{REQUEST_FAILED}{}", error.message);
        }
    }

    /// Tell everybody about the window that ends `now`, and begin the next one.
    fn show(
        &mut self,
        now: Instant,
        summary: MetricsSummary,
        saturation: SaturationInfo,
        target_rps: f64,
    ) {
        let current_rps = self.saturation.request_rate();
        tracing::info!(
            tick_requests = summary.total_requests,
            total_requests = self.total_aggregate.total_requests(),
            smoothed_rps = current_rps,
            target_rps,
            error_rate = summary.error_rate,
            p99_ms = summary.latency_p99_ns.map(|ns| ns as f64 / 1e6),
            "coordinator tick"
        );

        if let Some(callback) = &mut self.on_window {
            callback(&self.tick_aggregate, &self.total_aggregate);
        }
        self.tick_aggregate.reset();
        if let Some(watch) = &mut self.workers_watch {
            watch.tick(now, &self.saturation, &self.timer_handle.stats);
        }

        if let Some(callback) = &mut self.on_progress {
            let elapsed = netanvil_clock::since(self.start_time);
            callback(&ProgressUpdate {
                elapsed,
                measured: elapsed.saturating_sub(self.measure_from - self.start_time),
                remaining: self.test_duration.saturating_sub(elapsed),
                current_rps,
                target_rps,
                counts: self.total_aggregate.counts(),
                window: summary,
                latencies: LatencyBuckets::of(self.total_aggregate.histogram()),
                first_errors: first_errors(&self.total_aggregate, self.start_time),
                backpressure_drops: self.saturation.dropped(&self.timer_handle.stats),
                saturation,
                packets: self.total_aggregate.packet_counters(),
                controller_state: self.control.state(),
            });
        }
    }

    pub(crate) fn handle_external_command(&mut self, command: WorkerCommand) {
        if let WorkerCommand::Hold(HoldCommand::Hold(rps)) = command {
            if !is_valid_rate(rps) {
                tracing::warn!(rps, "ignoring command with invalid request rate");
                return;
            }
        }
        let forward = match command {
            WorkerCommand::Hold(command) => {
                self.control.hold(command);
                // Zero before the start.
                let at = netanvil_clock::since(self.start_time);
                self.holds.follow(&self.control, at);
                return;
            }
            WorkerCommand::ControllerUpdate {
                action,
                params,
                response_tx,
            } => {
                let _ = response_tx.send(self.control.reconfigure(&action, &params));
                return;
            }
            WorkerCommand::ControllerInfo { response_tx } => {
                if let Some(view) = self.control.view() {
                    let _ = response_tx.send(view);
                }
                return;
            }
            WorkerCommand::ControllerInBrief { response_tx } => {
                if let Some(view) = self.control.view_in_brief() {
                    let _ = response_tx.send(view);
                }
                return;
            }
            WorkerCommand::UpdateTargets(targets) => {
                if let Some(watch) = &mut self.workers_watch {
                    watch.new_targets(&targets);
                }
                TimerCommand::UpdateTargets(targets)
            }
            WorkerCommand::UpdateMetadata(headers) => TimerCommand::UpdateMetadata(headers),
            WorkerCommand::Stop => {
                let at = *self.stopped.get_or_insert_with(netanvil_clock::now);
                self.cut_off = true;
                for worker in &self.io_workers {
                    let _ = worker.control_tx.send(WorkerControl::AbandonLate);
                }
                TimerCommand::Stop { at }
            }
            WorkerCommand::EndLoad => {
                let at = *self.stopped.get_or_insert_with(netanvil_clock::now);
                TimerCommand::Stop { at }
            }
            WorkerCommand::StopNow => {
                self.stopped.get_or_insert_with(netanvil_clock::now);
                self.cut_off = true;
                self.drain_timeout = Duration::ZERO;
                abort(&self.timer_handle, &self.io_workers);
                return;
            }
        };
        let _ = self.timer_handle.command_tx.send(forward);
    }

    /// Apply a change of the rate that does not depend on measurements.
    fn change_rate(&mut self) {
        let previous = self.control.rate();
        let rps = self.control.update(None);
        if rps != previous {
            tracing::info!(previous_rps = previous, new_rps = rps, "rate changed");
            // The workers have reported about the time with the old one.
            self.collect();
            let now = netanvil_clock::now();
            self.saturation.change_target(now, rps);
            self.set_rate(rps, now);
        }
    }

    /// The timer thread distributes the total rate to the workers.
    fn set_rate(&self, rps: f64, at: Instant) {
        let command = TimerCommand::UpdateRate { rps, at };
        let _ = self.timer_handle.command_tx.send(command);
    }
}

/// Make all threads end without waiting for anything.
fn abort(timer: &TimerThreadHandle, workers: &[IoWorkerHandle]) {
    let _ = timer.command_tx.send(TimerCommand::Abort);
    for worker in workers {
        let _ = worker.control_tx.send(WorkerControl::Abort);
    }
}
