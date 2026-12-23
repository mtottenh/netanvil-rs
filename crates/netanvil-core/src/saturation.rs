//! Decides whether the client or the server limits the achieved load.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use netanvil_metrics::AggregateMetrics;
use netanvil_types::{MetricsSnapshot, SaturationAssessment, SaturationInfo, ServerSignal};

use crate::timer_thread::TimerStats;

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

/// What is in flight at a worker, as of its latest report. Kept apart from the
/// aggregates, because a gauge must not be summed over time.
#[derive(Clone, Copy, Default)]
struct WorkerLoad {
    in_flight: u64,
    capacity: u64,
}

/// Compares the load that was due with the one that was generated, tick by tick
/// and over the whole test.
pub(crate) struct SaturationDetector {
    workers: Vec<WorkerLoad>,
    recent: RecentLoad,
    stall: StallDetector,
    /// Total rate that the timer thread follows.
    target: f64,
    last_tick: Instant,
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
    /// Counters of the timer thread at the last tick.
    dispatched: u64,
    dropped: u64,
    /// Timer drops at the end of the warmup.
    warmup_dropped: Option<u64>,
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
            workers: vec![WorkerLoad::default(); num_workers],
            recent: RecentLoad::new(control_interval * 3, start),
            stall: StallDetector::default(),
            target: 0.0,
            last_tick: start,
            end: start.checked_add(test_duration),
            paused_since: None,
            measure_from: start,
            // Workers report twice per tick.
            report_interval: control_interval / 2,
            expected: 0.0,
            dispatched: 0,
            dropped: 0,
            warmup_dropped: None,
            last_assessment: SaturationAssessment::Healthy,
            in_flight_limit_warned: false,
        }
    }

    pub fn measure_from(&mut self, time: Instant) {
        self.measure_from = time;
    }

    /// Nothing is due from `since` on, until this is called with `None`.
    pub fn pause(&mut self, since: Option<Instant>) {
        self.paused_since = since;
    }

    pub fn end_warmup(&mut self, timer: &TimerStats) {
        self.warmup_dropped = Some(timer.dropped.load(Ordering::Relaxed));
    }

    /// A worker has reported.
    pub fn observe(&mut self, worker: usize, report: &MetricsSnapshot) {
        self.workers[worker] = WorkerLoad {
            in_flight: report.in_flight_count,
            capacity: report.in_flight_capacity,
        };
    }

    pub fn in_flight(&self) -> u64 {
        self.workers.iter().map(|w| w.in_flight).sum()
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
        let expected = self.due(self.last_tick, now);
        self.expected += self.due(self.last_tick.max(self.measure_from), now);
        self.last_tick = now;
        self.target = target;
        self.recent.push(now, tick.total_requests(), expected);

        let dispatched = timer.dispatched.load(Ordering::Relaxed);
        let dropped = timer.dropped.load(Ordering::Relaxed);
        let mut load = Load {
            expected,
            dispatched: dispatched - self.dispatched,
            dropped: dropped - self.dropped,
            ..self.in_flight_load()
        };
        (self.dispatched, self.dropped) = (dispatched, dropped);
        let service_p99 = total.service_time_histogram().value_at_quantile(0.99);
        load.stalled = self.stall.is_stalled(
            now,
            &load,
            tick,
            Duration::from_nanos(service_p99),
            self.report_interval,
        );

        let info = SaturationInfo {
            rate_achievement: self.recent.achievement(),
            ..assess(&load, tick)
        };
        self.log_transition(&info, tick.total_errors());
        self.warn_about_in_flight_limit(&info);
        info
    }

    /// Set the target for the time until the first tick.
    pub fn start(&mut self, target: f64) {
        self.target = target;
    }

    /// Assess the whole test after its end.
    pub fn finish(&mut self, total: &AggregateMetrics, timer: &TimerStats) -> SaturationInfo {
        let counts = total.counts();
        let dropped = timer.dropped.load(Ordering::Relaxed);
        // The warmup may have been all there was.
        let warmup_dropped = self.warmup_dropped.unwrap_or(dropped);
        let load = Load {
            expected: self.expected,
            dispatched: counts.requests + counts.in_flight_drops + total.abandoned_requests(),
            dropped: dropped - warmup_dropped,
            // `stalled` is not set: what was never answered has been abandoned.
            ..self.in_flight_load()
        };
        let info = SaturationInfo {
            rate_achievement: achievement(counts.requests, self.expected),
            ..assess(&load, total)
        };
        self.warn_about_in_flight_limit(&info);
        info
    }

    fn in_flight_load(&self) -> Load {
        Load {
            in_flight: self.in_flight(),
            in_flight_capacity: self.workers.iter().map(|w| w.capacity).sum(),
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
            ?previous,
            backpressure_ratio = info.backpressure_ratio,
            scheduling_delay_mean_ns = info.scheduling_delay_mean_ns,
            rate_achievement = info.rate_achievement,
            in_flight_drops = info.in_flight_drops,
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
    /// The server stopped answering, see [`StallDetector`].
    pub stalled: bool,
}

impl Load {
    fn at_in_flight_limit(&self) -> bool {
        self.in_flight_capacity > 0 && self.in_flight >= self.in_flight_capacity
    }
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
            let p99_ns = tick.service_time_histogram().value_at_quantile(0.99);
            self.last_service_time = Some(Duration::from_nanos(p99_ns));
            self.waiting = None;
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

    let info = SaturationInfo {
        backpressure_drops: load.dropped,
        backpressure_ratio: ratio(load.dropped, load.dispatched + load.dropped),
        timer_lag_mean_ns: mean(metrics.timer_lag_sum_ns()),
        timer_lag_max_ns: metrics.timer_lag_max_ns(),
        channel_transit_mean_ns: mean(metrics.channel_transit_sum_ns()),
        channel_transit_max_ns: metrics.channel_transit_max_ns(),
        dispatch_gap_mean_ns: mean(metrics.dispatch_gap_sum_ns()),
        dispatch_gap_max_ns: metrics.dispatch_gap_max_ns(),
        scheduling_delay_mean_ns: mean(metrics.total_delay_sum_ns()),
        scheduling_delay_max_ns: metrics.total_delay_max_ns(),
        delayed_request_ratio: ratio(metrics.total_delay_count_over_1ms(), requests),
        rate_achievement: 1.0,
        cpu_affinity_ratio: metrics.cpu_affinity_ratio(),
        tcp_rtt_mean_ms: metrics.tcp_rtt_mean_us() / 1000.0,
        tcp_rtt_max_ms: metrics.tcp_rtt_max_us() as f64 / 1000.0,
        tcp_retransmit_ratio: metrics.tcp_retransmit_ratio(),
        assessment: SaturationAssessment::Healthy,
        in_flight_drops: metrics.counts().in_flight_drops,
        in_flight_count: load.in_flight,
        in_flight_capacity: load.in_flight_capacity,
        server_signals: server_signals(load, metrics),
    };
    let client = client_is_behind(load, &info);
    let server = !info.server_signals.is_empty();
    SaturationInfo {
        assessment: match (client, server) {
            (false, false) => SaturationAssessment::Healthy,
            (true, false) => SaturationAssessment::ClientSaturated,
            (false, true) => SaturationAssessment::ServerSaturated,
            (true, true) => SaturationAssessment::BothSaturated,
        },
        ..info
    }
}

/// The client is behind if it does not start requests on schedule. Requests
/// that were started but have not completed are not its fault, so completions
/// play no part in this.
fn client_is_behind(load: &Load, info: &SaturationInfo) -> bool {
    let attempted = (load.dispatched + load.dropped) as f64;
    // Randomness of the arrivals, and events next to the edges of the period.
    let tolerance = 3.0 * load.expected.sqrt() + 1.0;
    let too_few = attempted + tolerance < 0.9 * load.expected;

    too_few
        || info.backpressure_ratio > 0.01
        || info.scheduling_delay_mean_ns > 5_000_000
        || info.delayed_request_ratio > 0.10
}

/// Signs that the server fails requests or does not answer them. Judged by
/// service time, because delay inside the client says nothing about the server.
fn server_signals(load: &Load, metrics: &AggregateMetrics) -> Vec<ServerSignal> {
    let requests = metrics.total_requests();
    let service_p99_ns = metrics.service_time_histogram().value_at_quantile(0.99);
    // Requests are only withheld because earlier ones are still unanswered.
    let withheld = metrics.counts().in_flight_drops;
    let abandoned = metrics.abandoned_requests();
    let limit_reached =
        ratio(withheld, requests + withheld) > 0.01 || (requests == 0 && load.at_in_flight_limit());

    [
        (
            ServerSignal::Errors,
            ratio(metrics.total_errors(), requests) > 0.05,
        ),
        (ServerSignal::SlowResponses, service_p99_ns > 5_000_000_000),
        (ServerSignal::InFlightLimit, limit_reached),
        (ServerSignal::NoResponses, load.stalled),
        (
            ServerSignal::Unfinished,
            ratio(abandoned, requests + abandoned) > 0.05,
        ),
    ]
    .into_iter()
    .filter_map(|(signal, present)| present.then_some(signal))
    .collect()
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
    use netanvil_types::{ExecutionResult, MetricsCollector, TimingBreakdown};
    use std::time::{Duration, Instant};
    use SaturationAssessment::*;

    /// Metrics of `n` requests, each started `delay` late.
    fn metrics(n: u64, delay: Duration, service: Duration, drops: u64) -> AggregateMetrics {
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
                response_size: 0,
                error: None,
                response_headers: None,
                response_body: None,
            });
        }
        let mut snapshot = collector.snapshot();
        snapshot.counts.in_flight_drops = drops;
        let mut aggregate = AggregateMetrics::new();
        aggregate.merge(&snapshot);
        aggregate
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
        let info = assess(&on_schedule(5), &aggregate);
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
    fn delay_inside_the_client_does_not_blame_the_server() {
        let info = assess(&on_schedule(1000), &metrics(1000, 6000 * MS, MS, 0));
        assert_eq!(info.assessment, ClientSaturated);
        let info = assess(&on_schedule(1000), &metrics(1000, MS / 10, 6000 * MS, 0));
        assert_eq!(info.assessment, ServerSaturated);
    }

    #[test]
    fn more_than_a_few_unfinished_requests_are_not_healthy() {
        let signals = |completed, abandoned| {
            let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
            snapshot.abandoned_requests = abandoned;
            let mut aggregate = metrics(completed, MS / 10, MS, 0);
            aggregate.merge(&snapshot);
            assess(&on_schedule(completed + abandoned), &aggregate).server_signals
        };
        assert_eq!(signals(401, 399), [ServerSignal::Unfinished]);
        assert_eq!(signals(980, 20), []);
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
