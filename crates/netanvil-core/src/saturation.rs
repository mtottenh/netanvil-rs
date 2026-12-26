//! Decides whether the client or the server limits the achieved load.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use netanvil_metrics::histogram::new_latency_histogram;
use netanvil_metrics::AggregateMetrics;
use netanvil_types::{
    ClientSignal, ConnectionUse, MetricsSnapshot, SaturationAssessment, SaturationInfo,
    ServerSignal, WorkerDrops,
};

use crate::timer_thread::{HandoutCounts, TimerStats};

/// The requests of the last few ticks, for a rate that does not jump.
struct RecentLoad {
    /// End of a tick, completed requests, and requests that were due.
    ticks: VecDeque<(Instant, u64, f64)>,
    length: Duration,
    /// Start of the oldest tick.
    since: Instant,
}

impl RecentLoad {
    fn new(length: Duration, start: Instant) -> Self {
        Self {
            ticks: VecDeque::new(),
            length,
            since: start,
        }
    }

    fn push(&mut self, now: Instant, requests: u64, expected: f64) {
        self.ticks.push_back((now, requests, expected));
        while let Some(&(end, ..)) = self.ticks.front() {
            if now.saturating_duration_since(end) <= self.length {
                break;
            }
            self.since = end;
            self.ticks.pop_front();
        }
    }

    fn requests(&self) -> u64 {
        self.ticks.iter().map(|(_, requests, _)| requests).sum()
    }

    fn request_rate(&self) -> f64 {
        let Some((last, ..)) = self.ticks.back() else {
            return 0.0;
        };
        let secs = last.saturating_duration_since(self.since).as_secs_f64();
        self.requests() as f64 / secs.max(0.001)
    }

    /// See [`achievement`]. Each tick counts with the rate that was in force.
    fn achievement(&self) -> f64 {
        let expected = self.ticks.iter().map(|(_, _, expected)| expected).sum();
        achievement(self.requests(), expected)
    }
}

/// Ratio of completed to expected requests. 1.0 if none were due.
fn achievement(requests: u64, expected: f64) -> f64 {
    if expected <= 0.0 {
        return 1.0;
    }
    (requests as f64 / expected).min(2.0)
}

/// Time a worker may be late with a report before it counts as unresponsive.
const REPORT_GRACE: Duration = Duration::from_millis(500);

/// Ticks after a worker was unresponsive that still show the consequences:
/// answers that waited for it look slow, and requests have timed out.
const TICKS_TO_RECOVER: u32 = 2;

/// What is in flight at a worker, as of its latest report. Kept apart from the
/// aggregates, because a gauge must not be summed over time.
#[derive(Clone, Copy)]
struct WorkerLoad {
    in_flight: u64,
    connections: Option<ConnectionUse>,
    capacity: u64,
    reported_at: Instant,
}

/// Whether the numbers can be blamed on the server.
#[derive(Default)]
struct Responsiveness {
    /// Workers are unresponsive now.
    failing: bool,
    /// Ticks for which the server is not judged.
    unclear_ticks: u32,
    /// Workers were unresponsive since the end of the warmup.
    failed: bool,
    /// What was held against the server while all workers were responsive.
    server_signals: Vec<ServerSignal>,
}

/// Compares the load that was due with the one that was generated, tick by tick
/// and over the whole test.
pub(crate) struct SaturationDetector {
    workers: Vec<WorkerLoad>,
    recent: RecentLoad,
    stall: StallDetector,
    was_stalled: bool,
    usual_speed: UsualSpeed,
    responsiveness: Responsiveness,
    /// Total rate that the timer thread follows.
    pub target: f64,
    /// Since when, or since the last tick if that is later.
    target_since: Instant,
    /// Requests that were due between the last tick and `target_since`.
    due_before: f64,
    /// Nothing is due any more from then on, `None` if that is too far away.
    end: Option<Instant>,
    /// Since when the timer thread may not send any more.
    paused_since: Option<Instant>,
    /// End of the warmup, which is no part of the result.
    measure_from: Instant,
    /// How old the workers' reports can be.
    report_interval: Duration,
    /// Requests that were due since the end of the warmup.
    expected: f64,
    /// Counters of the timer thread for each worker at the last tick.
    handed_out: Vec<HandoutCounts>,
    /// Where each worker runs.
    cpus: Vec<Option<usize>>,
    last_assessment: SaturationAssessment,
    in_flight_limit_warned: bool,
}

impl SaturationDetector {
    pub fn new(
        num_workers: usize,
        start: Instant,
        test_duration: Duration,
        control_interval: Duration,
    ) -> Self {
        Self {
            workers: vec![
                WorkerLoad {
                    in_flight: 0,
                    connections: None,
                    capacity: 0,
                    reported_at: start,
                };
                num_workers
            ],
            recent: RecentLoad::new(control_interval * 3, start),
            stall: StallDetector::default(),
            was_stalled: false,
            usual_speed: UsualSpeed::default(),
            responsiveness: Responsiveness::default(),
            target: 0.0,
            target_since: start,
            due_before: 0.0,
            end: start.checked_add(test_duration),
            paused_since: None,
            measure_from: start,
            // Workers report twice per tick.
            report_interval: control_interval / 2,
            expected: 0.0,
            handed_out: vec![HandoutCounts::default(); num_workers],
            cpus: vec![None; num_workers],
            last_assessment: SaturationAssessment::Healthy,
            in_flight_limit_warned: false,
        }
    }

    pub fn measure_from(&mut self, time: Instant) {
        self.measure_from = time;
    }

    /// The CPU that each worker is pinned to, for the explanations.
    pub fn set_cpus(&mut self, cpus: Vec<Option<usize>>) {
        self.cpus = cpus;
    }

    /// Nothing is due from `since` on, until this is called with `None`.
    pub fn pause(&mut self, since: Option<Instant>) {
        self.paused_since = since;
    }

    /// The test ends now, before the planned end. If it ran out of requests, the
    /// last one still has the time until the next would have been due.
    pub fn stop(&mut self, now: Instant) {
        let at = self.paused_since.map_or(now, |since| since.max(now));
        self.end = Some(self.end.map_or(at, |end| end.min(at)));
    }

    pub fn end_warmup(&mut self) {
        self.responsiveness.failed = false;
    }

    /// A worker has reported.
    pub fn observe(&mut self, worker: usize, report: &MetricsSnapshot) {
        self.observe_at(worker, report, netanvil_clock::now());
    }

    pub(crate) fn observe_at(
        &mut self,
        worker: usize,
        report: &MetricsSnapshot,
        reported_at: Instant,
    ) {
        self.workers[worker] = WorkerLoad {
            in_flight: report.in_flight_count,
            connections: report.connections,
            capacity: report.in_flight_capacity,
            reported_at,
        };
    }

    pub fn in_flight(&self) -> u64 {
        self.workers.iter().map(|w| w.in_flight).sum()
    }

    /// `None` if one of the workers does not know.
    fn connections(&self) -> Option<ConnectionUse> {
        self.workers.iter().map(|worker| worker.connections).sum()
    }

    /// For how long a worker has not reported, if that is too long.
    pub fn silence(&self, worker: usize, now: Instant) -> Option<Duration> {
        let silence = now.saturating_duration_since(self.workers[worker].reported_at);
        (silence > 2 * self.report_interval + REPORT_GRACE).then_some(silence)
    }

    /// Requests that were due between the last two ticks.
    pub fn due_in_last_tick(&self) -> f64 {
        self.recent.ticks.back().map_or(0.0, |(_, _, due)| *due)
    }

    /// Requests that were due since the last tick until `time`, which is after the latest
    /// change of the target.
    pub fn due_until(&self, time: Instant) -> f64 {
        self.due_before + self.due(self.target_since, time)
    }

    /// `now`, or the end of the test if that was earlier.
    pub fn within_test(&self, now: Instant) -> Instant {
        self.end.map_or(now, |end| end.min(now))
    }

    /// Requests that the timer thread has dropped so far, not counting those of
    /// the warmup.
    pub fn dropped(&self, timer: &TimerStats) -> u64 {
        timer.total_measured().dropped
    }

    /// Completed requests per second during the last few ticks.
    pub fn request_rate(&self) -> f64 {
        self.recent.request_rate()
    }

    /// Requests that were due between two times.
    fn due(&self, from: Instant, until: Instant) -> f64 {
        // Even if this tick is late.
        let ends = [self.end, self.paused_since];
        let until = ends.into_iter().flatten().fold(until, Instant::min);
        self.target * until.saturating_duration_since(from).as_secs_f64()
    }

    /// The timer thread gets a new target.
    pub fn change_target(&mut self, now: Instant, target: f64) {
        self.due_before += self.due(self.target_since, now);
        self.expected += self.due(self.target_since.max(self.measure_from), now);
        // Before the start, nothing is due.
        self.target_since = self.target_since.max(now);
        self.target = target;
    }

    /// Assess the time since the last tick, with what was measured in it and in
    /// the whole test so far. Then the timer thread gets a new `target`.
    pub fn tick(
        &mut self,
        now: Instant,
        tick: &AggregateMetrics,
        total: &AggregateMetrics,
        timer: &TimerStats,
        target: f64,
    ) -> SaturationInfo {
        self.change_target(now, target);
        let expected = std::mem::take(&mut self.due_before);
        self.recent.push(now, tick.total_requests(), expected);

        let handed_out: Vec<_> = timer.per_worker().collect();
        let earlier = std::mem::replace(&mut self.handed_out, handed_out);
        let per_worker: Vec<_> = (self.handed_out.iter().zip(earlier))
            .map(|(now, earlier)| now.since(earlier))
            .collect();
        let new: HandoutCounts = per_worker.iter().copied().sum();
        self.usual_speed.observe(tick.service_time_histogram());
        let mut load = Load {
            expected,
            dispatched: new.dispatched,
            dropped: new.dropped,
            ..self.state(total)
        };
        let unresponsive = (0..self.workers.len()).any(|w| self.silence(w, now).is_some());
        let service_p99 = total.service_time_histogram().value_at_quantile(0.99);
        load.stalled = self.stall.is_stalled(
            now,
            &load,
            tick,
            Duration::from_nanos(service_p99),
            self.report_interval,
        );
        self.was_stalled = load.stalled;

        let responsiveness = &mut self.responsiveness;
        responsiveness.failing = unresponsive;
        if unresponsive {
            responsiveness.failed = true;
            responsiveness.unclear_ticks = TICKS_TO_RECOVER + 1;
        }
        let mut info = SaturationInfo {
            rate_achievement: self.recent.achievement(),
            ..assess(&load, tick)
        };
        name_workers(&mut info, &per_worker, &self.cpus);
        if unresponsive {
            info.client_signals.push(ClientSignal::UnresponsiveWorker);
        }
        if responsiveness.unclear_ticks > 0 {
            responsiveness.unclear_ticks -= 1;
            info.server_signals.clear();
        }
        for signal in &info.server_signals {
            if !responsiveness.server_signals.contains(signal) {
                responsiveness.server_signals.push(*signal);
            }
        }
        let info = concluded(info);
        self.log_transition(&info, tick.total_errors());
        self.warn_about_in_flight_limit(&info);
        info
    }

    /// Set the target for the time until the first tick.
    pub fn start(&mut self, target: f64) {
        self.target = target;
    }

    /// Assess the whole test after its end. `stuck` tells whether there are
    /// workers that did not stop.
    pub fn finish(
        &mut self,
        total: &AggregateMetrics,
        timer: &TimerStats,
        stuck: bool,
    ) -> SaturationInfo {
        if stuck {
            // Since the last tick, if it was not noticed before.
            self.responsiveness.failing = true;
            self.responsiveness.failed = true;
        }
        // The last request had time until the next one would have been due,
        // even if the test ended before.
        if let Some(until) = self.paused_since {
            self.expected += self.due(self.target_since.max(self.measure_from), until);
        }
        let counts = total.counts();
        let load = Load {
            expected: self.expected,
            dispatched: counts.requests
                + counts.generator_errors
                + counts.in_flight_drops
                + total.abandoned_requests(),
            dropped: self.dropped(timer),
            ended_in_silence: self.was_stalled,
            // `stalled` is not set: what was never answered has been abandoned.
            ..self.state(total)
        };
        let mut info = SaturationInfo {
            rate_achievement: achievement(counts.requests, self.expected),
            // Those of the last moment say nothing about the test.
            connections: None,
            ..assess(&load, total)
        };
        let per_worker: Vec<_> = timer.per_worker_measured().collect();
        name_workers(&mut info, &per_worker, &self.cpus);
        let responsiveness = &self.responsiveness;
        if responsiveness.failed {
            info.client_signals.push(ClientSignal::UnresponsiveWorker);
            // The totals include the consequences.
            info.server_signals.retain(|signal| match signal {
                ServerSignal::Unfinished => !responsiveness.failing,
                signal => responsiveness.server_signals.contains(signal),
            });
        }
        let info = concluded(info);
        self.warn_about_in_flight_limit(&info);
        info
    }

    /// What does not belong to any period. `total` is the test so far.
    fn state(&self, total: &AggregateMetrics) -> Load {
        Load {
            in_flight: self.in_flight(),
            connections: self.connections(),
            in_flight_capacity: self.workers.iter().map(|w| w.capacity).sum(),
            usual_service_ns: self.usual_speed.of(total),
            ..Default::default()
        }
    }

    fn log_transition(&mut self, info: &SaturationInfo, errors: u64) {
        let previous = std::mem::replace(&mut self.last_assessment, info.assessment);
        if info.assessment == previous {
            return;
        }
        if info.assessment == SaturationAssessment::Healthy {
            tracing::info!(
                ?previous,
                rate_achievement = info.rate_achievement,
                "saturation recovered"
            );
            return;
        }
        tracing::warn!(
            assessment = ?info.assessment,
            server_signals = ?info.server_signals,
            client_signals = ?info.client_signals,
            ?previous,
            backpressure_ratio = info.backpressure_ratio,
            scheduling_delay_mean_ns = info.scheduling_delay_mean_ns,
            rate_achievement = info.rate_achievement,
            in_flight_drops = info.in_flight_drops,
            workers_behind = info.describe_workers_behind(),
            errors,
            "saturation detected"
        );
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
}

/// What happened to the load during one tick, or during the whole test.
#[derive(Debug, Clone, Default)]
pub(crate) struct Load {
    /// Requests the target rate called for.
    pub expected: f64,
    /// Requests the timer thread handed to a worker.
    pub dispatched: u64,
    /// Requests the timer thread dropped because a worker was behind.
    pub dropped: u64,
    /// Requests in flight now, and the limit (0 = unlimited).
    pub in_flight: u64,
    pub in_flight_capacity: u64,
    /// How the connections are used now, if that is known.
    pub connections: Option<ConnectionUse>,
    /// The server stopped answering, see [`StallDetector`].
    pub stalled: bool,
    /// That was so until the end of the test.
    pub ended_in_silence: bool,
    /// See [`UsualSpeed`].
    pub usual_service_ns: Option<u64>,
}

impl Load {
    fn at_in_flight_limit(&self) -> bool {
        self.in_flight_capacity > 0 && self.in_flight >= self.in_flight_capacity
    }
}

/// How long the server takes for a request when it is doing well: the lowest
/// median service time in any part of the test so far.
///
/// The median of the whole test would become that of the bad times if they last
/// for long enough. More requests per part make it less a matter of luck, which
/// lowers the result if service times vary a lot.
#[derive(Default)]
struct UsualSpeed {
    /// Of the requests since the last part.
    recent: Option<Histogram<u64>>,
    best_ns: Option<u64>,
}

impl UsualSpeed {
    const REQUESTS_PER_PART: u64 = 100;

    fn observe(&mut self, tick: &Histogram<u64>) {
        let recent = self.recent.get_or_insert_with(new_latency_histogram);
        recent
            .add(tick)
            .expect("histograms of latencies have the same range");
        if recent.len() >= Self::REQUESTS_PER_PART {
            let median = recent.value_at_quantile(0.5);
            self.best_ns = Some(self.best_ns.map_or(median, |best| best.min(median)));
            recent.reset();
        }
    }

    /// `total` is the test so far, which has to do until there is a part.
    fn of(&self, total: &AggregateMetrics) -> Option<u64> {
        self.best_ns.or_else(|| median(total))
    }
}

/// Median service time, `None` if no request was successful.
fn median(metrics: &AggregateMetrics) -> Option<u64> {
    let service = metrics.service_time_histogram();
    (!service.is_empty()).then(|| service.value_at_quantile(0.5))
}

/// Notices when a server that did answer no longer does.
///
/// A tick without completions means nothing by itself: the rate may be low or
/// the latency long. But requests that were already waiting at an earlier tick
/// should have been answered after the usual time.
#[derive(Default)]
pub(crate) struct StallDetector {
    /// Service time (p99) of the last requests that were answered.
    last_service_time: Option<Duration>,
    /// First observation since the last answer with requests in flight, and
    /// their number.
    waiting: Option<(Instant, u64)>,
}

impl StallDetector {
    /// Evaluate one tick. `service_p99` is that of the whole test so far, and
    /// `max_age` how old the numbers can be.
    pub fn is_stalled(
        &mut self,
        now: Instant,
        load: &Load,
        tick: &AggregateMetrics,
        service_p99: Duration,
        max_age: Duration,
    ) -> bool {
        if tick.total_requests() > 0 {
            self.waiting = None;
        }
        // Failures have no service time.
        if !tick.service_time_histogram().is_empty() {
            let p99_ns = tick.service_time_histogram().value_at_quantile(0.99);
            self.last_service_time = Some(Duration::from_nanos(p99_ns));
        }
        if load.in_flight == 0 {
            self.waiting = None;
            return false;
        }
        let (since, count) = *self.waiting.get_or_insert((now, load.in_flight));
        let Some(last) = self.last_service_time else {
            // Nothing to compare with: it could just be slow.
            return false;
        };
        let usual = last.max(service_p99);
        // A single request may take unusually long. If others pile up behind
        // it, it is not alone.
        let growing = load.in_flight > count || load.at_in_flight_limit();
        growing && now.saturating_duration_since(since) > 2 * usual + max_age
    }
}

/// Combine the load with the metrics of the same period.
///
/// `rate_achievement` is left for the caller, who knows the reporting window.
pub(crate) fn assess(load: &Load, metrics: &AggregateMetrics) -> SaturationInfo {
    let requests = metrics.total_requests();
    let mean = |sum: u64| sum.checked_div(requests).unwrap_or(0);
    let service = metrics.service_time_histogram();

    let mut info = SaturationInfo {
        backpressure_drops: load.dropped,
        backpressure_ratio: ratio(load.dropped, load.dispatched + load.dropped),
        timer_delay_mean_ns: mean(metrics.timer_delay_sum_ns()),
        timer_delay_max_ns: metrics.timer_delay_max_ns(),
        worker_delay_mean_ns: mean(metrics.worker_delay_sum_ns()),
        worker_delay_max_ns: metrics.worker_delay_max_ns(),
        task_delay_mean_ns: mean(metrics.task_delay_sum_ns()),
        task_delay_max_ns: metrics.task_delay_max_ns(),
        scheduling_delay_mean_ns: mean(metrics.total_delay_sum_ns()),
        scheduling_delay_max_ns: metrics.total_delay_max_ns(),
        delayed_request_ratio: ratio(metrics.total_delay_count_over_1ms(), requests),
        connection_wait_mean_ns: metrics.counts().connection_wait_mean_ns().unwrap_or(0),
        connection_wait_max_ns: metrics.connection_waits().max_ns,
        connection_wait_ratio: ratio(metrics.connection_waits().longer_than_service, requests),
        service_time_usual_ns: load.usual_service_ns,
        service_time_mean_ns: (!service.is_empty()).then(|| service.mean() as u64),
        handout_lead_mean_ns: metrics.handout_lead_sum_ns().checked_div(requests),
        spin_ratio: metrics.spin_ratio(),
        rate_achievement: 1.0,
        cpu_affinity_ratio: metrics.cpu_affinity_ratio(),
        tcp_rtt_mean_ms: metrics.tcp_rtt_mean_us().map(|us| us / 1000.0),
        tcp_rtt_max_ms: metrics.tcp_rtt_max_us().map(|us| us as f64 / 1000.0),
        tcp_retransmit_ratio: metrics.tcp_retransmit_ratio(),
        assessment: SaturationAssessment::Healthy,
        in_flight_drops: metrics.counts().in_flight_drops,
        in_flight_count: load.in_flight,
        connections: load.connections,
        in_flight_capacity: load.in_flight_capacity,
        server_signals: server_signals(load, metrics),
        client_signals: Vec::new(),
        // Up to the caller as well.
        workers_behind: Some(0),
        only_some_workers_behind: false,
        worst_workers: Vec::new(),
    };
    info.client_signals = client_signals(load, &info, metrics);
    concluded(info)
}

/// Part of the requests that workers can drop without being too slow.
const MAX_DROPPED: f64 = 0.01;

/// Find the workers that are the problem rather than the load as a whole: they
/// drop a much larger part of their requests than the median worker. Notes how
/// many there are, the worst of them, and whether the others keep up.
///
/// This does not wait until the drops matter for the whole test. With many
/// workers, one that is stuck half of the time costs less than 1% of all
/// requests.
fn name_workers(info: &mut SaturationInfo, per_worker: &[HandoutCounts], cpus: &[Option<usize>]) {
    /// Longer lists do not help to find out what is wrong.
    const MAX_LISTED: usize = 3;
    /// With fewer, one of several workers with random drops often has twice as many
    /// as another.
    const MIN_DROPS: u64 = 30;
    // The totals say everything about a single worker.
    if per_worker.len() < 2 {
        return;
    }
    let part = |counts: &HandoutCounts| ratio(counts.dropped, counts.due());
    // Not all others together: one very bad worker would hide a second one. Of two
    // in the middle, the better one, so that one of two workers can be named.
    let mut parts: Vec<_> = per_worker.iter().map(part).collect();
    parts.sort_by(f64::total_cmp);
    let median = parts[(parts.len() - 1) / 2];
    let is_behind = |own: &HandoutCounts| {
        own.dropped >= MIN_DROPS && part(own) > MAX_DROPPED && part(own) > 2.0 * median
    };
    let (mut behind, others): (Vec<_>, Vec<_>) = per_worker
        .iter()
        .enumerate()
        .partition(|(_, counts)| is_behind(counts));
    behind.sort_by_key(|(_, counts)| std::cmp::Reverse(counts.dropped));
    let others: HandoutCounts = others.into_iter().map(|(_, counts)| *counts).sum();
    info.workers_behind = Some(behind.len() as u64);
    info.only_some_workers_behind = !behind.is_empty() && part(&others) <= MAX_DROPPED;
    let worst = behind.into_iter().take(MAX_LISTED);
    info.worst_workers = worst
        .map(|(worker, counts)| WorkerDrops {
            worker,
            cpu: cpus.get(worker).copied().flatten(),
            requests_due: counts.due(),
            backpressure_drops: counts.dropped,
        })
        .collect();
}

/// Draw the conclusion from the signals.
fn concluded(info: SaturationInfo) -> SaturationInfo {
    SaturationInfo {
        assessment: SaturationAssessment::from_signals(&info.client_signals, &info.server_signals),
        ..info
    }
}

/// Requests that were abandoned while they waited for a busy worker. The others
/// are those that are still in flight.
fn never_started(load: &Load, metrics: &AggregateMetrics) -> u64 {
    metrics.abandoned_requests().saturating_sub(load.in_flight)
}

/// The client is behind if it does not start requests on schedule. Requests
/// that were started but have not completed are not its fault, so completions
/// play no part in this.
fn client_signals(
    load: &Load,
    info: &SaturationInfo,
    metrics: &AggregateMetrics,
) -> Vec<ClientSignal> {
    let attempted = (load.dispatched + load.dropped) as f64;
    // Randomness of the arrivals, and events next to the edges of the period.
    let tolerance = 3.0 * load.expected.sqrt() + 1.0;
    let too_few = attempted + tolerance < 0.9 * load.expected;

    let requests = metrics.total_requests();
    let late = is_late(
        requests,
        metrics.total_delay_count_over_1ms(),
        metrics.total_delay_sum_ns(),
    );
    let too_busy = info.backpressure_ratio > MAX_DROPPED
        || never_started(load, metrics) as f64 > 0.05 * attempted;
    let counts = metrics.counts();
    let failed = ratio(
        counts.not_issued + counts.generator_errors,
        counts.requests + counts.generator_errors,
    );
    present([
        (ClientSignal::TooFewRequests, too_few),
        (ClientSignal::Backpressure, too_busy),
        (ClientSignal::LateStarts, late),
        (ClientSignal::Errors, failed > 0.05),
        (
            ClientSignal::TooFewConnections,
            counts.many_gave_up() || waits_dominate(metrics),
        ),
    ])
}

/// Whether a worker, or all of them together, starts its requests late: 5 ms on
/// average, or more than a tenth of them by a millisecond. `delayed` is how many.
pub fn is_late(requests: u64, delayed: u64, delay_sum_ns: u64) -> bool {
    let mean_ns = delay_sum_ns.checked_div(requests).unwrap_or(0);
    are_enough(delayed, requests) && (mean_ns > 5_000_000 || ratio(delayed, requests) > 0.10)
}

/// Mean wait for a connection that is worth telling.
const NOTICEABLE_WAIT_NS: u64 = 1_000_000;

/// Whether requests spent more time waiting for a connection than the server
/// took for them.
///
/// How long a wait has to be to matter depends on the server: 100 ms are long if
/// replies take 10, and little if they take a second. A few requests with long
/// waits do not count, nor do waits of less than a millisecond, which are normal
/// if requests happen to come together at a fast server. If the connections are
/// really too few for the rate, the queue grows, and the waits are soon longer
/// than that, however fast the server is.
///
/// This does not tell whether the connections are too few or the server is too
/// slow. Nothing that is measured here does: with service times that vary a lot,
/// as those of a cache do, a server that is as fast as ever looks like one that
/// was slower at times.
fn waits_dominate(metrics: &AggregateMetrics) -> bool {
    let waits = metrics.connection_waits();
    let (requests, longer) = (metrics.total_requests(), waits.longer_than_service);
    are_enough(longer, requests)
        && ratio(longer, requests) >= 0.10
        && metrics.counts().connection_wait_ns > waits.service_sum_ns
        && metrics.counts().connection_wait_mean_ns() >= Some(NOTICEABLE_WAIT_NS)
}

/// Whether so many of the requests were delayed that this says something. Among a
/// few, one hiccup of the machine delays a tenth of them.
fn are_enough(delayed: u64, requests: u64) -> bool {
    const MIN_DELAYED: u64 = 10;
    delayed >= MIN_DELAYED.min(requests.div_ceil(2)).max(3)
}

fn present<S, const N: usize>(signals: [(S, bool); N]) -> Vec<S> {
    let present = signals.into_iter().filter(|(_, present)| *present);
    present.map(|(signal, _)| signal).collect()
}

/// Signs that the server fails requests or does not answer them. Judged by
/// service time, because delay inside the client says nothing about the server.
fn server_signals(load: &Load, metrics: &AggregateMetrics) -> Vec<ServerSignal> {
    let requests = metrics.total_requests();
    let service_p99_ns = metrics.service_time_histogram().value_at_quantile(0.99);
    // Requests are only withheld because earlier ones are still unanswered.
    let withheld = metrics.counts().in_flight_drops;
    let unanswered = metrics.abandoned_requests() - never_started(load, metrics);
    let limit_reached =
        ratio(withheld, requests + withheld) > 0.01 || (requests == 0 && load.at_in_flight_limit());

    // Those that failed inside the client may never have got to the server, and a queue
    // can have any number of them.
    let client_errors = metrics.counts().client_errors;
    let (errors, judged) = (
        metrics.total_errors() - client_errors,
        requests - client_errors,
    );
    // One of the few that are left says little about the server.
    let are_errors_enough = errors >= 3 || client_errors <= judged;
    // Most requests that have no answer are then in the queue for connections, and
    // the server has never seen them. It may still be too slow, but this does not
    // show it.
    let only_queued = waits_dominate(metrics) && !load.ended_in_silence;

    present([
        (
            ServerSignal::Errors,
            ratio(errors, judged) > 0.05 && are_errors_enough,
        ),
        (ServerSignal::SlowResponses, service_p99_ns > 5_000_000_000),
        (ServerSignal::InFlightLimit, limit_reached && !only_queued),
        (ServerSignal::NoResponses, load.stalled),
        (
            ServerSignal::Unfinished,
            ratio(unanswered, requests + unanswered) > 0.05 && !only_queued,
        ),
    ])
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_metrics::HdrMetricsCollector;
    use netanvil_types::{
        ClientError, ExecutionError, ExecutionResult, MetricsCollector, TimingBreakdown,
    };
    use rand::{rngs::SmallRng, SeedableRng};
    use rand_distr::{Distribution, Exp1};
    use std::time::{Duration, Instant};
    use SaturationAssessment::*;

    /// Metrics of `n` requests, each started `delay` late.
    fn metrics(n: u64, delay: Duration, service: Duration, drops: u64) -> AggregateMetrics {
        let mut aggregate = AggregateMetrics::new();
        aggregate.merge(&snapshot(n, delay, service, drops));
        aggregate
    }

    fn snapshot(n: u64, delay: Duration, service: Duration, drops: u64) -> MetricsSnapshot {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        let intended_time = Instant::now();
        let started = intended_time + delay;
        for request_id in 0..n {
            collector.record(&ExecutionResult {
                request_id,
                intended_time,
                sent_time: started,
                actual_time: started,
                dispatch_time: started,
                timing: TimingBreakdown {
                    total: service,
                    ..Default::default()
                },
                status: Some(200),
                bytes_sent: 0,
                bytes_received: 0,
                response_size: 0,
                error: None,
                response_headers: None,
                response_body: None,
            });
        }
        let mut snapshot = collector.snapshot();
        snapshot.counts.in_flight_drops = drops;
        snapshot
    }

    const MS: Duration = Duration::from_millis(1);

    fn on_schedule(n: u64) -> Load {
        Load {
            expected: n as f64,
            dispatched: n,
            ..Default::default()
        }
    }

    #[test]
    fn load_withheld_at_the_in_flight_limit_is_the_servers_fault() {
        // 1000 started or dropped, few completed.
        let info = assess(&on_schedule(1000), &metrics(100, MS / 10, MS, 900));
        assert_eq!(info.assessment, ServerSaturated);
    }

    #[test]
    fn a_full_limit_without_completions_is_not_healthy() {
        let load = Load {
            in_flight: 10,
            in_flight_capacity: 10,
            ..on_schedule(0)
        };
        let info = assess(&load, &metrics(0, MS, MS, 0));
        assert_eq!(info.assessment, ServerSaturated);
    }

    #[test]
    fn a_server_that_never_answered_is_not_healthy() {
        let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
        snapshot.abandoned_requests = 5;
        let mut aggregate = AggregateMetrics::new();
        aggregate.merge(&snapshot);
        let load = Load {
            in_flight: 5,
            ..on_schedule(5)
        };
        let info = assess(&load, &aggregate);
        assert_eq!(info.assessment, ServerSaturated);
    }

    #[test]
    fn requests_still_in_flight_are_not_the_clients_fault() {
        let info = assess(&on_schedule(1000), &metrics(500, MS / 10, 500 * MS, 0));
        assert_eq!(info.assessment, Healthy);
    }

    #[test]
    fn dispatching_too_little_is_the_clients_fault() {
        let load = Load {
            expected: 2000.0,
            ..on_schedule(1000)
        };
        let info = assess(&load, &metrics(1000, MS / 10, MS, 0));
        assert_eq!(info.assessment, ClientSaturated);
    }

    #[test]
    fn a_request_near_the_edge_of_a_slow_tick_is_not_a_deficit() {
        let load = Load {
            expected: 1.0,
            ..on_schedule(0)
        };
        assert_eq!(assess(&load, &metrics(0, MS, MS, 0)).assessment, Healthy);
    }

    #[test]
    fn a_few_late_starts_are_an_accident() {
        let signals = |on_time, late| {
            let mut aggregate = metrics(on_time, MS / 10, MS, 0);
            aggregate.merge(&snapshot(late, 50 * MS, MS, 0));
            assess(&on_schedule(on_time + late), &aggregate).client_signals
        };
        for (on_time, late) in [(8, 2), (1, 2), (91, 9), (950, 50)] {
            assert_eq!(signals(on_time, late), [], "{late} late");
        }
        for (on_time, late) in [(4, 6), (0, 3), (80, 20), (800, 200)] {
            assert_eq!(signals(on_time, late), [ClientSignal::LateStarts]);
        }
    }

    /// Signals of requests that waited for a connection, and then took so long,
    /// both in microseconds.
    fn signals_of_waits(
        requests: impl IntoIterator<Item = (u64, u64)>,
    ) -> (Vec<ClientSignal>, Vec<ServerSignal>) {
        let mut snapshot = snapshot(0, MS, MS, 0);
        for (wait, service) in requests {
            let histogram = &mut snapshot.service_time_histogram;
            histogram.record(service * 1000).unwrap();
            snapshot.counts.requests += 1;
            snapshot.counts.connection_wait_ns += wait * 1000;
            snapshot.connection_waits.add(wait * 1000, service * 1000);
        }
        let requests = snapshot.counts.requests;
        let mut aggregate = AggregateMetrics::new();
        aggregate.merge(&snapshot);
        let load = Load {
            usual_service_ns: median(&aggregate),
            ..on_schedule(requests)
        };
        let info = assess(&load, &aggregate);
        (info.client_signals, info.server_signals)
    }

    #[test]
    fn a_growing_queue_for_connections_is_noticed_with_any_server() {
        // Half as many connections as the rate needs.
        for service in [100, 5_000, 1_000_000] {
            let requests = (0..1000).map(|i| (i * service / 2, service));
            let expected = (vec![ClientSignal::TooFewConnections], vec![]);
            assert_eq!(signals_of_waits(requests), expected, "{service}");
        }
    }

    #[test]
    fn waits_that_do_not_matter_are_healthy() {
        let healthy = (vec![], vec![]);
        // Twice as long as the reply takes, but nobody cares.
        assert_eq!(signals_of_waits([(200, 100); 1000]), healthy);
        // Shorter than the reply takes, although others would call it long.
        assert_eq!(signals_of_waits([(300_000, 1_000_000); 1000]), healthy);
        // Only a few requests.
        let few = (0..1000).map(|i| (if i < 90 { 900_000 } else { 0 }, 5_000));
        assert_eq!(signals_of_waits(few), healthy);
        assert_eq!(signals_of_waits([(9000, 10), (9000, 10)]), healthy);
        // More of them, but the others have no reason to complain.
        let some = (0..1000).map(|i| (if i < 150 { 20_000 } else { 0 }, 10_000));
        assert_eq!(signals_of_waits(some), healthy);
    }

    #[test]
    fn waits_that_end_with_the_timeout_do_not_look_like_a_pause() {
        // There is time for one more reply, and the others are given up.
        let requests = (0..1000).map(|i| ((i * 1000).min(200_000), 150_000));
        let expected = (vec![ClientSignal::TooFewConnections], vec![]);
        assert_eq!(signals_of_waits(requests), expected);
    }

    /// They are not sent, or not finished, because of the connections.
    #[test]
    fn requests_that_are_still_queued_are_not_blamed_on_the_server() {
        let server_signals = |wait_ns: u64, drops, abandoned| {
            let mut snapshot = snapshot(0, MS, MS, drops);
            snapshot.abandoned_requests = abandoned;
            for i in 0..100u64 {
                snapshot.counts.requests += 1;
                snapshot.counts.connection_wait_ns += i * wait_ns;
                snapshot.connection_waits.add(i * wait_ns, 5_000_000);
            }
            let mut aggregate = AggregateMetrics::new();
            aggregate.merge(&snapshot);
            let load = Load {
                in_flight: abandoned,
                usual_service_ns: Some(5_000_000),
                ..on_schedule(200)
            };
            assess(&load, &aggregate).server_signals
        };
        for (drops, abandoned, signal) in [
            (100, 0, ServerSignal::InFlightLimit),
            (0, 100, ServerSignal::Unfinished),
        ] {
            assert_eq!(server_signals(0, drops, abandoned), [signal]);
            assert_eq!(server_signals(5_000_000, drops, abandoned), []);
        }
    }

    /// A client that sends at a constant rate over a few connections, first come,
    /// first served. Times are in seconds.
    #[derive(Clone, Copy)]
    struct Model {
        rps: u64,
        connections: usize,
        timeout: f64,
        /// 0 = unlimited.
        max_in_flight: u64,
        secs: u64,
        /// How long the test waits for answers after that.
        drain: u64,
    }

    const MODEL: Model = Model {
        rps: 100,
        connections: 5,
        timeout: 30.0,
        max_in_flight: 0,
        secs: 20,
        drain: 1,
    };

    impl Model {
        /// The assessment of each second, and that of the whole test. `takes`
        /// tells how long the server takes for a request that it gets at some
        /// time.
        fn run(self, takes: impl Fn(f64, u64) -> f64) -> (Vec<SaturationInfo>, SaturationInfo) {
            let start = Instant::now();
            let at = |secs: f64| start + Duration::from_secs_f64(secs);
            let mut free_from = vec![0.0_f64; self.connections];
            // The end of each request, or None if it is not sent.
            let mut requests: Vec<(f64, Option<(f64, ExecutionResult)>)> = Vec::new();
            for n in 0..self.rps * self.secs {
                let due = n as f64 / self.rps as f64;
                let ends = requests.iter().filter_map(|(_, sent)| sent.as_ref());
                let in_flight = ends.filter(|(end, _)| *end > due).count() as u64;
                if self.max_in_flight > 0 && in_flight >= self.max_in_flight {
                    requests.push((due, None));
                    continue;
                }
                let connection = free_from.iter_mut().min_by(|a, b| a.total_cmp(b)).unwrap();
                let wait = (*connection - due).clamp(0.0, self.timeout);
                let left = self.timeout - wait;
                let service = if left > 0.0 {
                    takes(due + wait, n)
                } else {
                    0.0
                };
                let error = match () {
                    _ if left <= 0.0 => {
                        let limit = self.connections;
                        Some(ClientError::PoolExhausted { limit }.into())
                    }
                    _ if service > left => Some(ExecutionError::Timeout),
                    _ => None,
                };
                let end = due + wait + service.min(left);
                if left > 0.0 {
                    *connection = end;
                }
                let result = ExecutionResult {
                    request_id: n,
                    intended_time: at(due),
                    sent_time: at(due),
                    actual_time: at(due),
                    dispatch_time: at(due),
                    timing: TimingBreakdown {
                        connection_wait: Duration::from_secs_f64(wait),
                        total: Duration::from_secs_f64(end - due),
                        ..Default::default()
                    },
                    status: error.is_none().then_some(200),
                    bytes_sent: 0,
                    bytes_received: 0,
                    response_size: 0,
                    error,
                    response_headers: None,
                    response_body: None,
                };
                requests.push((due, Some((end, result))));
            }

            let second = Duration::from_secs(1);
            let length = Duration::from_secs(self.secs);
            let mut detector = SaturationDetector::new(1, start, length, second);
            detector.start(self.rps as f64);
            let timer = TimerStats::new(1);
            timer.measure_from(start);
            let collector = HdrMetricsCollector::new(0, vec![], false);
            let mut total = AggregateMetrics::new();
            let mut ticks = Vec::new();
            let mut last = 0.0;
            for t in 1..=self.secs + self.drain {
                let now = t as f64;
                let is_now = |time: f64| last < time && time <= now;
                let mut due = 0;
                let mut drops = 0;
                let mut in_flight = 0;
                for (time, sent) in &requests {
                    let is_due = is_now(*time) || (t == 1 && *time == 0.0);
                    due += u64::from(is_due);
                    match sent {
                        Some((end, result)) if is_now(*end) => collector.record(result),
                        Some((end, _)) => in_flight += u64::from(*time <= now && *end > now),
                        None => drops += u64::from(is_due),
                    }
                }
                timer.count_dispatched(0, due, start);
                let mut snapshot = collector.snapshot();
                snapshot.counts.in_flight_drops = drops;
                snapshot.in_flight_count = in_flight;
                snapshot.in_flight_capacity = self.max_in_flight;
                detector.observe(0, &snapshot);
                detector.workers[0].reported_at = at(now);
                let mut tick = AggregateMetrics::new();
                tick.merge(&snapshot);
                total.merge(&snapshot);
                ticks.push(detector.tick(at(now), &tick, &total, &timer, self.rps as f64));
                last = now;
            }
            let mut unfinished = collector.snapshot();
            unfinished.abandoned_requests = detector.in_flight();
            total.merge(&unfinished);
            let end = detector.finish(&total, &timer, false);
            (ticks, end)
        }
    }

    /// Answers in 20 ms, but nothing at the end of each second.
    fn pauses(length: f64) -> impl Fn(f64, u64) -> f64 {
        move |now, _| match now.fract() {
            part if part < 1.0 - length => 0.02,
            part => 1.0 - part + 0.02,
        }
    }

    /// Different from one request to the next, 100 ms on average.
    fn exponential(_: f64, n: u64) -> f64 {
        let random: f64 = Exp1.sample(&mut SmallRng::seed_from_u64(n));
        0.1 * random
    }

    /// Nothing tells these from each other, so nobody is blamed. What is known is
    /// that requests waited, and how long the server took.
    #[test]
    fn waits_for_connections_do_not_say_whose_fault_they_are() {
        type Server = Box<dyn Fn(f64, u64) -> f64>;
        let slow_from =
            |start| -> Server { Box::new(move |now, _| if now < start { 0.02 } else { 0.2 }) };
        let lack = |rps, connections| Model {
            rps,
            connections,
            ..MODEL
        };
        let long_drain = |model| Model { drain: 60, ..model };
        let mixed = |_: f64, n: u64| if n * 7 % 10 < 6 { 0.002 } else { 0.1 };
        let cases: [(&str, Model, Server); 13] = [
            ("slow from half", MODEL, slow_from(10.0)),
            ("slow nearly always", MODEL, slow_from(1.5)),
            ("pauses of 0.75 s", MODEL, Box::new(pauses(0.75))),
            ("pauses of 0.3 s", MODEL, Box::new(pauses(0.3))),
            (
                "6% take a second",
                MODEL,
                Box::new(|_, n| if n % 50 < 3 { 1.0 } else { 0.02 }),
            ),
            ("slow from the start", MODEL, Box::new(|_, _| 0.2)),
            ("twice as many needed", lack(20, 1), Box::new(|_, _| 0.1)),
            ("a few more needed", lack(12, 1), Box::new(|_, _| 0.1)),
            ("fast server", lack(1000, 1), Box::new(|_, _| 0.002)),
            ("irregular", lack(200, 10), Box::new(exponential)),
            (
                "irregular, worked off",
                long_drain(lack(200, 10)),
                Box::new(exponential),
            ),
            ("cache", lack(500, 10), Box::new(mixed)),
            (
                "cache, worked off",
                long_drain(lack(500, 10)),
                Box::new(mixed),
            ),
        ];
        for (case, model, takes) in cases {
            let limited = Model {
                max_in_flight: 50,
                ..model
            };
            for model in [model, limited] {
                let (ticks, end) = model.run(&takes);
                let expected = [ClientSignal::TooFewConnections];
                assert_eq!(end.client_signals, expected, "{case}: {end:?}");
                assert_eq!(end.server_signals, [], "{case}: {end:?}");
                // At first, a pause can reach the in-flight limit before anything
                // has waited.
                let waits = ticks.iter().filter(|t| t.client_signals == expected);
                assert!(waits.clone().count() >= 5, "{case}");
                for info in waits {
                    assert_eq!(info.server_signals, [], "{case}: {info:?}");
                }
            }
        }
    }

    /// That is no matter of connections.
    #[test]
    fn silence_until_the_end_is_held_against_the_server_despite_the_waits() {
        let (_, end) = MODEL.run(|now, _| match now {
            ..1.0 => 0.02,
            ..5.0 => 0.2,
            _ => 1000.0,
        });
        assert_eq!(end.client_signals, [ClientSignal::TooFewConnections]);
        assert_eq!(end.server_signals, [ServerSignal::Unfinished], "{end:?}");
    }

    /// The median of the whole test becomes that of the bad times if they last.
    #[test]
    fn the_usual_service_time_is_that_of_the_good_times() {
        let ms = |ns: Option<u64>| (ns.unwrap() as f64 / 1e6).round();
        for start in [1.5, 10.0] {
            let (_, end) = MODEL.run(|now, _| if now < start { 0.02 } else { 0.2 });
            assert_eq!(ms(end.service_time_usual_ns), 20.0, "{end:?}");
            assert!(ms(end.service_time_mean_ns) > 40.0, "{end:?}");
        }
        let (_, end) = MODEL.run(|_, _| 0.2);
        assert_eq!(ms(end.service_time_usual_ns), 200.0);
        assert_eq!(ms(end.service_time_mean_ns), 200.0);
        let (_, end) = MODEL.run(|_, _| 1000.0);
        assert_eq!(end.service_time_usual_ns, None);
        assert_eq!(end.service_time_mean_ns, None);
    }

    /// With the queue from before the end, the numbers of these seconds are not
    /// those of the load that is due.
    #[test]
    fn a_queue_that_is_worked_off_after_the_load_says_nothing_about_the_server() {
        let model = Model {
            rps: 200,
            connections: 10,
            drain: 20,
            ..MODEL
        };
        let (ticks, _) = model.run(exponential);
        for info in &ticks[20..] {
            assert_eq!(info.server_signals, [], "{info:?}");
        }
    }

    #[test]
    fn waits_are_part_of_the_assessment() {
        let model = Model {
            rps: 20,
            connections: 1,
            secs: 5,
            ..MODEL
        };
        let (_, end) = model.run(|_, _| 0.1);
        // The n-th waits for 50 ms longer than the one before.
        assert_eq!(end.connection_wait_max_ns / 1_000_000, 2_950);
        assert_eq!(end.connection_wait_mean_ns / 1_000_000, 1_475);
        assert_eq!((end.connection_wait_ratio * 60.0).round(), 57.0);
        assert_eq!(end.assessment, WaitedForConnections);
    }

    #[test]
    fn delay_inside_the_client_does_not_blame_the_server() {
        let info = assess(&on_schedule(1000), &metrics(1000, 6000 * MS, MS, 0));
        assert_eq!(info.assessment, ClientSaturated);
        let info = assess(&on_schedule(1000), &metrics(1000, MS / 10, 6000 * MS, 0));
        assert_eq!(info.assessment, ServerSaturated);
    }

    #[test]
    fn more_than_a_few_unfinished_requests_are_not_healthy() {
        let signals = |completed, in_flight, abandoned| {
            let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
            snapshot.abandoned_requests = abandoned;
            let mut aggregate = metrics(completed, MS / 10, MS, 0);
            aggregate.merge(&snapshot);
            let load = Load {
                in_flight,
                ..on_schedule(completed + abandoned)
            };
            let info = assess(&load, &aggregate);
            (info.client_signals, info.server_signals)
        };
        let server = (vec![], vec![ServerSignal::Unfinished]);
        assert_eq!(signals(401, 399, 399), server);
        assert_eq!(signals(980, 20, 20), (vec![], vec![]));
        // Most were waiting for a worker, not for the server.
        let client = (vec![ClientSignal::Backpressure], vec![]);
        assert_eq!(signals(401, 1, 399), client);
    }

    #[test]
    fn requests_that_fail_inside_the_client_do_not_blame_the_server() {
        let signals = |errors, client_errors, not_issued, not_generated| {
            let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
            snapshot.counts.requests = 100;
            snapshot.counts.generator_errors = not_generated;
            snapshot.counts.errors = errors;
            snapshot.counts.client_errors = client_errors;
            snapshot.counts.not_issued = not_issued;
            let mut aggregate = AggregateMetrics::new();
            aggregate.merge(&snapshot);
            let info = assess(&on_schedule(100), &aggregate);
            (info.client_signals, info.server_signals)
        };
        let errors = (vec![ClientSignal::Errors], vec![]);
        assert_eq!(signals(10, 10, 10, 0), errors);
        assert_eq!(signals(0, 0, 0, 10), errors);
        assert_eq!(
            signals(10, 10, 0, 0),
            (vec![ClientSignal::TooFewConnections], vec![])
        );
        assert_eq!(signals(10, 0, 0, 0), (vec![], vec![ServerSignal::Errors]));
        // Of those that the server got, half failed, or few.
        let waits = vec![ClientSignal::TooFewConnections];
        let blamed = vec![ServerSignal::Errors];
        assert_eq!(signals(97, 94, 0, 0), (waits.clone(), blamed.clone()));
        assert_eq!(signals(52, 50, 0, 0), (waits.clone(), vec![]));
        // One or two of so few can be an accident, unless it is just a short test.
        assert_eq!(signals(99, 98, 0, 0), (waits.clone(), vec![]));
        assert_eq!(signals(98, 96, 0, 0), (waits.clone(), vec![]));
        assert_eq!(signals(62, 60, 0, 0), (waits, vec![]));
        assert_eq!(signals(6, 0, 0, 0), (vec![], blamed));
    }

    /// Ticks of a second with one worker that is silent after 3 seconds, and
    /// reports again after 9 seconds, at a server that always `fails`.
    fn assess_a_silent_worker(fails: bool) -> (Vec<SaturationInfo>, SaturationInfo) {
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let timer = TimerStats::new(1);
        let mut detector = SaturationDetector::new(1, start, hour, 1000 * MS);
        let mut total = AggregateMetrics::new();
        let mut infos = Vec::new();
        for tick in 1..=15 {
            let now = start + Duration::from_secs(tick);
            let silent = (4..=9).contains(&tick);
            let service = if tick == 10 { 6000 * MS } else { MS };
            let requests = if silent { 0 } else { 100 };
            let mut seen = metrics(requests, MS / 10, service, 0);
            if !silent {
                let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
                snapshot.in_flight_count = 10;
                snapshot.in_flight_capacity = 10;
                // At the end of the silence, everything has timed out.
                snapshot.counts.errors = if fails || tick == 11 { 50 } else { 0 };
                detector.observe(0, &snapshot);
                detector.workers[0].reported_at = now;
                seen.merge(&snapshot);
            }
            total.merge(&seen_as_snapshot(&seen));
            infos.push(detector.tick(now, &seen, &total, &timer, 0.0));
        }
        let end = detector.finish(&total, &timer, false);
        (infos, end)
    }

    fn seen_as_snapshot(aggregate: &AggregateMetrics) -> MetricsSnapshot {
        let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
        snapshot.counts = aggregate.counts();
        snapshot.service_time_histogram = aggregate.service_time_histogram().clone();
        snapshot
    }

    fn handed_out(per_worker: &[(u64, u64)]) -> Vec<HandoutCounts> {
        let counts = |&(dispatched, dropped)| HandoutCounts {
            dispatched,
            dropped,
        };
        per_worker.iter().map(counts).collect()
    }

    #[test]
    fn workers_are_only_named_if_they_differ_from_the_others() {
        let named = |per_worker: &[(u64, u64)]| {
            let mut info = SaturationInfo::default();
            name_workers(&mut info, &handed_out(per_worker), &[]);
            let worst = info.worst_workers;
            (
                info.workers_behind.unwrap_or(0),
                worst.iter().map(|w| w.worker).collect::<Vec<_>>(),
            )
        };
        let none = (0, vec![]);
        assert_eq!(named(&[]), none);
        assert_eq!(named(&[(0, 0), (0, 0)]), none);
        // The totals say it all.
        assert_eq!(named(&[(100, 900)]), none);
        // All alike.
        assert_eq!(named(&[(500, 500), (510, 490), (490, 510)]), none);
        // One that is much worse, but others are not good either.
        assert_eq!(named(&[(100, 900), (700, 300), (690, 310)]), (1, vec![0]));
        assert_eq!(named(&[(1000, 0), (0, 1000)]), (1, vec![1]));
        // Not worth mentioning.
        assert_eq!(named(&[(10_000, 0), (9_950, 50)]), none);
        assert_eq!(named(&[(20, 0), (11, 9)]), none);
        // By chance.
        assert_eq!(named(&[(296, 4), (285, 15)]), none);
        // The worst one does not hide the next.
        let two = [(100, 900), (400, 600), (1000, 0), (1000, 0)];
        assert_eq!(named(&two), (2, vec![0, 1]));
        // Most of them.
        assert_eq!(named(&[(100, 900), (100, 900), (1000, 0)]), none);
        // 0.4% of all requests, but a quarter of its own.
        let mut many = vec![(1000, 0); 64];
        many[40] = (750, 250);
        assert_eq!(named(&many), (1, vec![40]));
        for (worker, dropped) in [(3, 300), (5, 900), (7, 200), (9, 700)] {
            many[worker] = (1000 - dropped, dropped);
        }
        assert_eq!(named(&many), (5, vec![5, 9, 3]));
    }

    /// If the others are behind as well, the load as a whole is too much.
    #[test]
    fn only_some_workers_are_behind_if_the_others_keep_up_together() {
        let only_some = |per_worker: &[(u64, u64)]| {
            let mut info = SaturationInfo::default();
            name_workers(&mut info, &handed_out(per_worker), &[]);
            (
                info.workers_behind.unwrap_or(0),
                info.only_some_workers_behind,
            )
        };
        assert_eq!(only_some(&[(8_049, 3_951), (1_284, 10_716)]), (1, false));
        assert_eq!(only_some(&[(11_900, 100), (1_284, 10_716)]), (1, true));
        assert_eq!(only_some(&[(11_800, 200), (1_284, 10_716)]), (1, false));
        assert_eq!(only_some(&[(12_000, 0), (12_000, 0)]), (0, false));
        assert_eq!(only_some(&[(1_000, 11_000)]), (0, false));
        // One of the others drops a bit more than 1%, but all of them less.
        let many = [(1000, 0), (1000, 0), (980, 20), (100, 900)];
        assert_eq!(only_some(&many), (1, true));
    }

    /// Per tick from the drops since the last one, at the end without those of
    /// the warmup.
    #[test]
    fn a_worker_is_named_for_the_time_in_which_it_was_behind() {
        let start = Instant::now();
        let second = Duration::from_secs(1);
        let timer = TimerStats::new(2);
        timer.measure_from(start + second);
        let mut detector = SaturationDetector::new(2, start, 10 * second, second);
        detector.set_cpus(vec![Some(4), Some(6)]);
        let empty = AggregateMetrics::new();
        let mut tick = |at, drops: [u64; 2]| {
            for (worker, dropped) in drops.into_iter().enumerate() {
                timer.count_dispatched(worker, 100 - dropped, start + at);
                timer.count_drops(worker, dropped, start + at);
            }
            detector.tick(start + at + second, &empty, &empty, &timer, 200.0)
        };
        let drops = |worker, cpu, requests_due, backpressure_drops| WorkerDrops {
            worker,
            cpu: Some(cpu),
            requests_due,
            backpressure_drops,
        };
        assert_eq!(
            tick(Duration::ZERO, [90, 0]).worst_workers,
            [drops(0, 4, 100, 90)]
        );
        assert_eq!(tick(second, [0, 40]).worst_workers, [drops(1, 6, 100, 40)]);
        assert_eq!(tick(2 * second, [0, 0]).worst_workers, []);
        let end = detector.finish(&empty, &timer, false);
        assert_eq!(end.workers_behind, Some(1));
        assert_eq!(end.worst_workers, [drops(1, 6, 200, 40)]);
        assert_eq!(end.backpressure_drops, 40);
    }

    /// There is another assessment while the test waits for answers.
    #[test]
    fn nothing_is_due_after_a_test_was_stopped() {
        let start = Instant::now();
        let second = Duration::from_secs(1);
        let achievement = |used_up_at: Option<Duration>| {
            let timer = TimerStats::new(1);
            let mut detector = SaturationDetector::new(1, start, 100 * second, second);
            detector.start(10.0);
            let sent = metrics(10, Duration::ZERO, MS, 0);
            detector.pause(used_up_at.map(|at| start + at));
            detector.tick(start + second, &sent, &sent, &timer, 10.0);
            detector.stop(start + second);
            let none = AggregateMetrics::new();
            detector.tick(start + 5 * second, &none, &sent, &timer, 10.0);
            detector.finish(&sent, &timer, false).rate_achievement
        };
        assert_eq!(achievement(None), 1.0);
        // The last request has its time, though the test was stopped before.
        assert_eq!(achievement(Some(2 * second)), 0.5);
        assert_eq!(achievement(Some(second / 2)), 2.0);
    }

    #[test]
    fn a_server_is_not_blamed_for_a_worker_that_hangs() {
        let (ticks, end) = assess_a_silent_worker(false);
        let assessments: Vec<_> = ticks.iter().map(|info| info.assessment).collect();
        // It is noticed when the second report is missing.
        assert_eq!(assessments[4..9], [ClientSaturated; 5]);
        assert_eq!(assessments[9..], [Healthy; 6]);
        assert_eq!(end.client_signals, [ClientSignal::UnresponsiveWorker]);
        assert_eq!(end.server_signals, []);
    }

    #[test]
    fn a_failing_server_is_blamed_even_if_a_worker_hangs_later() {
        let (ticks, end) = assess_a_silent_worker(true);
        assert_eq!(ticks[1].assessment, ServerSaturated);
        assert_eq!(ticks[14].assessment, ServerSaturated);
        assert_eq!(end.assessment, BothSaturated);
        assert_eq!(end.server_signals, [ServerSignal::Errors]);
    }

    #[test]
    fn failures_do_not_make_the_usual_service_time_shorter() {
        let start = Instant::now();
        let mut detector = StallDetector::default();
        let failures = {
            let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
            snapshot.counts.requests = 5;
            snapshot.counts.errors = 5;
            let mut aggregate = AggregateMetrics::new();
            aggregate.merge(&snapshot);
            aggregate
        };
        let answers = metrics(1, MS, 3000 * MS, 0);
        let silence = metrics(0, MS, MS, 0);
        let mut stalled = |secs, in_flight, tick| {
            let load = Load {
                in_flight,
                ..Default::default()
            };
            let now = start + Duration::from_secs(secs);
            detector.is_stalled(now, &load, tick, MS, 500 * MS)
        };
        assert!(!stalled(1, 1, &answers));
        assert!(!stalled(2, 1, &failures));
        assert!(!stalled(6, 2, &silence));
        assert!(stalled(9, 2, &silence));
    }

    /// Ticks of 100ms at which requests with these arrival times (in ms) and a
    /// constant latency are seen as stalled. None is answered from `stall` on.
    fn stalled_ticks(arrivals: &[u64], latency: u64, stall: u64) -> Vec<u64> {
        let start = Instant::now();
        let mut detector = StallDetector::default();
        let mut p99 = Duration::ZERO;
        let ms = Duration::from_millis;
        let answers = metrics(1, MS / 10, ms(latency), 0);
        let silence = metrics(0, MS, MS, 0);
        let done_by = |t: u64| {
            let t = t.min(stall);
            arrivals.iter().filter(|a| *a + latency <= t).count() as u64
        };
        (1..=300)
            .map(|tick| tick * 100)
            .filter(|&t| {
                let completed = done_by(t) - done_by(t - 100);
                if completed > 0 {
                    p99 = ms(latency);
                }
                let load = Load {
                    in_flight: arrivals.iter().filter(|a| **a <= t).count() as u64 - done_by(t),
                    ..Default::default()
                };
                let tick = if completed > 0 { &answers } else { &silence };
                detector.is_stalled(start + ms(t), &load, tick, p99, ms(50))
            })
            .collect()
    }

    #[test]
    fn a_stall_is_noticed_soon() {
        let arrivals: Vec<_> = (0..30_000).step_by(5).collect();
        let stalled = stalled_ticks(&arrivals, 10, 15_000);
        assert!((15_000..16_000).contains(&stalled[0]), "{stalled:?}");
        assert_eq!(*stalled.last().unwrap(), 30_000);
    }

    #[test]
    fn low_rates_and_long_latencies_are_not_stalls() {
        use crate::PoissonScheduler;
        use netanvil_types::RequestScheduler;

        let regular: Vec<_> = (0..30_000).step_by(1429).collect(); // 0.7 rps
        for latency in [10, 900, 3500] {
            assert_eq!(stalled_ticks(&regular, latency, u64::MAX), [0; 0]);
            for seed in 0..20 {
                let start = Instant::now();
                let length = Some(Duration::from_secs(30));
                let mut poisson = PoissonScheduler::with_seed(5.0, start, length, seed);
                let arrivals: Vec<_> = std::iter::from_fn(|| poisson.next_request_time())
                    .map(|t| (t - start).as_millis() as u64)
                    .collect();
                assert_eq!(stalled_ticks(&arrivals, latency, u64::MAX), [0; 0]);
            }
        }
    }

    #[test]
    fn a_slow_first_answer_is_not_a_stall() {
        let arrivals: Vec<_> = (0..30_000).step_by(5).collect();
        assert_eq!(stalled_ticks(&arrivals, 20_000, u64::MAX), [0; 0]);
    }

    #[test]
    fn a_single_slow_request_is_not_a_stall() {
        let start = Instant::now();
        let mut detector = StallDetector::default();
        let (answers, silence) = (metrics(1, MS, MS, 0), metrics(0, MS, MS, 0));
        let mut stalled = |secs, in_flight, tick| {
            let load = Load {
                in_flight,
                ..Default::default()
            };
            let now = start + Duration::from_secs(secs);
            detector.is_stalled(now, &load, tick, MS, 500 * MS)
        };
        assert!(!stalled(1, 1, &answers));
        assert!(!stalled(5, 1, &silence));
        assert!(stalled(6, 2, &silence));
    }
}
