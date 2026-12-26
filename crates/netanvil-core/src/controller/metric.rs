//! Reading one metric out of a `MetricsSummary`, including its absence.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use netanvil_types::{InternalMetric, MetricRef, MissingSignalBehavior, SignalDirection};

use super::constraint::EvalContext;
use super::evidence::Evidence;
use super::presence::Presence;
use super::smoothing::Smoother;
use super::wrong_way::{Bound, WrongWay};

/// Bytes per second in one Mbps.
const BYTES_PER_MBIT: f64 = 125_000.0;
/// The fraction of requests above which the others are not typical any more.
const MAJORITY: f64 = 0.5;
/// Largest step after the loss of a signal, as the part of the rate that is left.
const LOWEST_RETREAT: f64 = 0.5;
/// Number of values that decide on it. The very last one may be an outlier, or
/// what the source says when it breaks.
const LATEST_VALUES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    /// Measured. `INFINITY` means "beyond anything that was recorded".
    Value(f64),
    /// Not in this window, but recent enough to wait for.
    Gap,
    /// Gone for longer than the configured patience.
    Lost(MissingSignalBehavior),
}

pub struct MetricSource {
    metric: MetricRef,
    presence: Presence,
    wrong_way: WrongWay,
    /// Latest values of a signal, and the rates that they reflect.
    latest: VecDeque<(f64, f64)>,
    failures: Failures,
}

/// Failure counts, for metrics that depend on them.
#[derive(Default)]
struct Failures {
    evidence: Evidence,
    /// Requests without service, to tell whether they are the majority.
    majority: Evidence,
    /// Why the value that was read last is infinite, if it is.
    unknown: Option<Unknown>,
}

/// The value of a percentile is not known, only that it is beyond any limit,
/// because too many requests got no answer.
#[derive(Clone, Copy)]
pub enum Unknown {
    /// This window has such requests.
    Now,
    /// Only earlier windows have, and too few requests have ended since to know
    /// whether that goes on.
    Recently,
    /// Only earlier windows have, and so many requests were answered since that it
    /// cannot have gone on. This is the value without the earlier windows.
    Before(Option<f64>),
}

/// Whether too many requests fail, from the best answer to the worst.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Exceeds {
    No,
    /// They did, and as many as now would hardly have succeeded if they still did.
    Before,
    /// They did, and it need not be over.
    Recently,
    Now,
}

impl Failures {
    fn clear(&mut self) {
        self.evidence.clear();
        self.majority.clear();
    }
}

impl MetricSource {
    pub fn new(metric: MetricRef, now: Instant) -> Self {
        Self {
            metric,
            presence: Presence::new(now),
            wrong_way: WrongWay::default(),
            latest: VecDeque::new(),
            failures: Failures::default(),
        }
    }

    pub fn direction(&self) -> SignalDirection {
        match &self.metric {
            MetricRef::External(ext) => ext.direction,
            MetricRef::Internal(_) => SignalDirection::HigherIsWorse,
        }
    }

    /// Control was handed back after a break.
    pub fn restart(&mut self, now: Instant) {
        self.presence.restart(now);
        self.latest.clear();
        self.failures.clear();
    }

    /// Somebody else decides on the rate from now on.
    pub fn pause(&mut self) {
        self.wrong_way.pause();
    }

    /// Why the value that was read last is infinite, if it is.
    pub fn unknown(&self) -> Option<Unknown> {
        self.failures.unknown
    }

    /// The rate was reduced: failures counted so far belong to the old rate.
    pub fn rate_was_cut(&mut self) {
        self.failures.clear();
    }

    /// How far apart values are: `interval`, or more if a signal does not have
    /// one in every control interval.
    pub fn spacing(&self, interval: Duration) -> Duration {
        self.presence.spacing().max(interval)
    }

    /// Time that is added to the feedback delay by `smoother`, and by waiting
    /// for the next value if there is not one in every `interval`.
    pub fn lag(&self, smoother: &Smoother, interval: Duration) -> Duration {
        smoother.lag() + (self.spacing(interval) - interval)
    }

    /// Notice whether there is a value without using it.
    pub fn watch(&mut self, ctx: &EvalContext) {
        if matches!(self.metric, MetricRef::External(_)) {
            self.read(ctx, None);
        }
    }

    /// The rate has been at a bound for another `dt`, or not, while it should
    /// bring the metric to `goal`.
    pub fn check_direction(&mut self, bound: Option<Bound>, dt: Duration, goal: f64) {
        if let MetricRef::External(signal) = &self.metric {
            let signal = (signal.name.as_str(), signal.direction);
            self.wrong_way.check(bound, dt, signal, goal);
        }
    }

    /// The rate to go down to if the signal was lost while it was beyond `goal`:
    /// there is not going to be any news that would lower the rate later. This is
    /// the right one if the signal is in proportion to the rate.
    pub fn retreat(&self, goal: f64) -> Option<f64> {
        let within = |value: f64| match self.direction() {
            SignalDirection::HigherIsWorse => goal / value.max(0.0),
            SignalDirection::LowerIsWorse => value.max(0.0) / goal,
        };
        let latest = self.latest.iter();
        let mut latest: Vec<_> = latest
            .map(|(value, rate)| (within(*value), *rate))
            .collect();
        latest.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (within, rate) = *latest.get(latest.len() / 2)?;
        // Also if it is off the scale, this is only one step.
        (within < 1.0).then(|| rate * within.max(LOWEST_RETREAT))
    }

    /// Whether a warning says why the signal is not where it should be.
    pub fn explains_a_miss(&self) -> bool {
        self.wrong_way.warning().is_some()
    }

    /// What the user has to know about the metric.
    pub fn warnings(&self) -> Vec<String> {
        let missing = match &self.metric {
            MetricRef::External(signal) => self.presence.warning(signal),
            MetricRef::Internal(_) => None,
        };
        missing
            .into_iter()
            .chain(self.wrong_way.warning())
            .collect()
    }

    /// Read the metric. If it is going to be compared with a `limit`, failure
    /// fractions take into account how many requests they are based on.
    pub fn read(&mut self, ctx: &EvalContext, limit: Option<f64>) -> Reading {
        let value = match &self.metric {
            MetricRef::Internal(metric) => internal(metric, ctx, limit, &mut self.failures),
            MetricRef::External(ext) => ctx
                .summary
                .external_signals
                .iter()
                .find(|(name, _)| *name == ext.name)
                .map(|(_, value)| *value),
        };
        let value = value.filter(|v| !v.is_nan());
        if let MetricRef::External(signal) = &self.metric {
            match value {
                Some(value) => {
                    self.presence.found(signal, ctx.now);
                    self.wrong_way.observe(ctx.rate, value);
                    let cause = ctx.history.rate_before(ctx.now, ctx.delay);
                    self.latest.push_back((value, cause.unwrap_or(ctx.rate)));
                    if self.latest.len() > LATEST_VALUES {
                        self.latest.pop_front();
                    }
                }
                None if self.presence.is_lost(signal, ctx.now) => {
                    // Nobody knows any more on which side of the goal it is.
                    self.wrong_way.pause();
                    return Reading::Lost(signal.on_missing);
                }
                None => {}
            }
        }
        // The arbiter deals with a target that stops completing requests.
        value.map_or(Reading::Gap, Reading::Value)
    }
}

fn internal(
    metric: &InternalMetric,
    ctx: &EvalContext,
    limit: Option<f64>,
    failures: &mut Failures,
) -> Option<f64> {
    let s = ctx.summary;
    let total = s.total_requests as f64;
    // `unit` is what a fraction of 1 is called in the unit of the metric.
    let mut fraction = |failed: f64, total: f64, unit: f64| {
        if total <= 0.0 {
            return None;
        }
        let value = match limit {
            Some(limit) => failures
                .evidence
                .judge(ctx.now, failed, total, limit / unit),
            None => failed / total,
        };
        Some(value * unit)
    };
    match metric {
        InternalMetric::LatencyP50 => latency_ms(ctx, s.latency_of_all.p50_ns, 0.50, failures),
        InternalMetric::LatencyP90 => latency_ms(ctx, s.latency_of_all.p90_ns, 0.90, failures),
        InternalMetric::LatencyP99 => latency_ms(ctx, s.latency_of_all.p99_ns, 0.99, failures),
        InternalMetric::ErrorRate => {
            // A request that could not be generated was due and failed.
            let ungenerated = s.generator_errors as f64;
            fraction(
                s.error_rate.unwrap_or(0.0) * total + ungenerated,
                total + ungenerated,
                100.0,
            )
        }
        InternalMetric::TimeoutFraction => {
            let judged = s.requests_without_client_errors() as f64;
            fraction(s.timeout_count as f64, judged, 1.0)
        }
        InternalMetric::InFlightDropFraction => {
            let attempted = ctx.rate * s.window_duration.as_secs_f64();
            fraction(s.in_flight_drops as f64, attempted, 1.0)
        }
        InternalMetric::ThroughputSend => s.throughput_send_bps.map(|v| v / BYTES_PER_MBIT),
        InternalMetric::ThroughputRecv => s.throughput_recv_bps.map(|v| v / BYTES_PER_MBIT),
    }
}

/// Requests that got no answer have no recorded latency, but are slower than the
/// others. So they move the percentile up, see [`Waited`](netanvil_types::Waited).
/// When they are more than the part of the distribution above it, the percentile
/// itself lies among them: it is longer than any limit, not what the survivors show.
///
/// Those not sent at the in-flight limit move the percentile up as well, but not
/// beyond the slowest answer. There is a constraint of its own for them, and here
/// they would count twice: a target that stops for a moment gets no request while
/// the limit is reached, so there are many of them, but the few that did wait show
/// how long it took.
///
/// Requests that the target turned down, with an error or by refusing the
/// connection, are left out, because a test can allow for some of them with an
/// `ErrorRate` constraint. But a target that turns down most of them does not
/// meet any limit either: a typical request gets no service at all, and the
/// latency of the few others would let the rate grow without end. At a low rate
/// it takes several windows to tell most from many. Requests that never involved
/// the target do not count at all.
fn latency_ms(
    ctx: &EvalContext,
    of_all_ns: Option<u64>,
    quantile: f64,
    failures: &mut Failures,
) -> Option<f64> {
    let s = ctx.summary;
    let answered = s.total_requests.saturating_sub(s.total_errors);
    let involved = |requests: u64| requests.saturating_sub(s.not_issued_count);
    let exceeds = |evidence: &mut Evidence, failed: u64, total: u64, limit: f64| {
        if total == 0 || evidence.judge(ctx.now, failed as f64, total as f64, limit) <= limit {
            Exceeds::No
        } else if failed > 0 {
            Exceeds::Now
        } else if evidence.is_over(limit) {
            Exceeds::Before
        } else {
            Exceeds::Recently
        }
    };
    // Both keep their history up to date.
    let most = exceeds(
        &mut failures.majority,
        involved(s.total_errors),
        involved(s.total_requests),
        MAJORITY,
    );
    let tail = exceeds(
        &mut failures.evidence,
        s.unanswered_count,
        answered.saturating_add(s.unanswered_count),
        // Exactly as many as this are allowed, however it is rounded.
        1.0 - quantile + 1e-12,
    );
    let of_window = of_all_ns.map(|ns| ns as f64 / 1e6);
    failures.unknown = match most.max(tail) {
        Exceeds::No => None,
        Exceeds::Before => Some(Unknown::Before(of_window)),
        Exceeds::Recently => Some(Unknown::Recently),
        Exceeds::Now => Some(Unknown::Now),
    };
    match failures.unknown {
        None => of_window,
        Some(_) => Some(f64::INFINITY),
    }
}

#[cfg(test)]
mod tests {
    use netanvil_metrics::histogram::quantile_ns;
    use netanvil_metrics::{summarize, LatencyHistograms};
    use netanvil_types::{
        Counts, ExternalMetricRef, LatencyPercentiles, Measured, MetricsSummary, Verdict,
        POLICY_TICK,
    };

    use super::super::history::RateHistory;
    use super::*;

    fn read(metric: MetricRef, summary: MetricsSummary, limit: Option<f64>) -> Reading {
        let now = Instant::now();
        MetricSource::new(metric, now).read(
            &EvalContext {
                summary: &summary,
                now,
                dt: 1.0,
                rate: 100.0,
                history: &RateHistory::default(),
                delay: POLICY_TICK,
                last_increase: None,
            },
            limit,
        )
    }

    fn p99_ns(p99_ns: Option<u64>) -> LatencyPercentiles {
        LatencyPercentiles {
            p99_ns,
            ..Default::default()
        }
    }

    #[test]
    fn requests_that_cannot_be_generated_are_errors() {
        let error_rate = |total_requests, generator_errors| {
            let summary = MetricsSummary {
                total_requests,
                error_rate: Some(0.5),
                generator_errors,
                ..Default::default()
            };
            read(
                MetricRef::Internal(InternalMetric::ErrorRate),
                summary,
                None,
            )
        };
        assert_eq!(error_rate(100, 100), Reading::Value(75.0));
        assert_eq!(error_rate(0, 100), Reading::Value(100.0));
    }

    #[test]
    fn requests_that_fail_inside_the_client_do_not_hide_timeouts() {
        let timeouts = |total_requests, client_errors, timeout_count, limit| {
            let summary = MetricsSummary {
                total_requests,
                client_errors,
                timeout_count,
                ..Default::default()
            };
            let metric = MetricRef::Internal(InternalMetric::TimeoutFraction);
            read(metric, summary, limit)
        };
        assert_eq!(timeouts(1000, 0, 10, None), Reading::Value(0.01));
        assert_eq!(timeouts(1000, 900, 10, None), Reading::Value(0.1));
        // Nothing is known about the target.
        assert_eq!(timeouts(1000, 1000, 0, None), Reading::Gap);
        let exceeds = |total, client_errors, timeout_count| {
            let reading = timeouts(total, client_errors, timeout_count, Some(0.01));
            matches!(reading, Reading::Value(value) if value > 0.01)
        };
        assert!(!exceeds(1000, 0, 10));
        assert!(exceeds(1000, 900, 10));
        // One timeout can be an accident, however few others there are.
        for judged in 1..100 {
            assert!(!exceeds(1000, 1000 - judged, 1), "{judged}");
        }
        assert!(exceeds(1000, 998, 2));
    }

    #[test]
    fn what_was_not_measured_is_a_gap_and_not_zero() {
        use InternalMetric::*;
        for metric in [
            LatencyP50,
            LatencyP90,
            LatencyP99,
            ErrorRate,
            TimeoutFraction,
            InFlightDropFraction,
            ThroughputSend,
            ThroughputRecv,
        ] {
            for limit in [None, Some(0.5)] {
                let empty = MetricsSummary {
                    throughput_send_bps: None,
                    throughput_recv_bps: None,
                    ..Default::default()
                };
                let reading = read(MetricRef::Internal(metric.clone()), empty, limit);
                assert_eq!(reading, Reading::Gap, "{metric:?}, {limit:?}");
            }
        }
        // Requests completed, but none has a latency.
        let no_latency = MetricsSummary {
            total_requests: 100,
            ..Default::default()
        };
        let reading = read(MetricRef::Internal(LatencyP99), no_latency, None);
        assert_eq!(reading, Reading::Gap);
    }

    #[test]
    fn failures_do_not_improve_the_latency() {
        let p99 = |total_errors, unanswered_count, latency_ms: Option<u64>| {
            let summary = MetricsSummary {
                total_requests: 10_000,
                total_errors,
                unanswered_count,
                latency_of_all: p99_ns(latency_ms.map(|ms| ms * 1_000_000)),
                ..Default::default()
            };
            let metric = MetricRef::Internal(InternalMetric::LatencyP99);
            read(metric, summary, Some(200.0))
        };
        assert_eq!(p99(50, 50, Some(10)), Reading::Value(10.0));
        // The p99 of all requests is among those that were never answered.
        assert_eq!(p99(300, 300, Some(10)), Reading::Value(f64::INFINITY));
        // Answers that are errors are a matter for an error rate constraint...
        assert_eq!(p99(300, 0, Some(10)), Reading::Value(10.0));
        assert_eq!(p99(5_000, 0, Some(10)), Reading::Value(10.0));
        // ...unless there is little else.
        assert_eq!(p99(5_001, 0, Some(10)), Reading::Value(f64::INFINITY));
        assert_eq!(p99(10_000, 0, None), Reading::Value(f64::INFINITY));
    }

    /// Both are about the same percentile, or a rate that a controller holds would
    /// not meet the criterion that belongs to it. Only drops at the in-flight limit
    /// are not infinitely slow for a controller, which has a constraint for them.
    #[test]
    fn a_criterion_and_a_controller_see_the_same_latency() {
        const DUE: u64 = 100_000;
        let judge = |metric, name: &str, unanswered: u64, dropped: u64, rejected: u64| {
            let answered = DUE - unanswered;
            let mut histograms = LatencyHistograms::default();
            for ns in (1..=answered).map(|n| n * 1000) {
                histograms.response_time.record(ns).unwrap();
            }
            let counts = Counts {
                requests: DUE - dropped + rejected,
                errors: unanswered - dropped + rejected,
                unanswered: unanswered - dropped,
                in_flight_drops: dropped,
                rejected,
                ..Default::default()
            };
            let window = summarize(&counts, &histograms, Duration::from_secs(1));
            let seen = read(MetricRef::Internal(metric), window, Some(50.0));
            let quantile = |q| quantile_ns(&histograms.response_time, q);
            let measured = Measured {
                duration: Duration::from_secs(1),
                counts,
                abandoned_requests: 0,
                backpressure_drops: 0,
                is_complete: true,
                rate_warnings: &[],
                response_time: &quantile,
                service_time: &quantile,
            };
            let criterion = format!("latency-{name} < 50").parse().unwrap();
            let actual = Verdict::new(&[criterion], &measured).criteria[1].actual;
            (seen, actual)
        };
        for (metric, name, percent) in [
            (InternalMetric::LatencyP50, "p50", 50),
            (InternalMetric::LatencyP90, "p90", 90),
            (InternalMetric::LatencyP99, "p99", 99),
        ] {
            let allowed = DUE / 100 * (100 - percent);
            for rejected in [0, 20_000] {
                for unanswered in [0, 1, allowed / 2, allowed, allowed + 1] {
                    for dropped in [0, unanswered / 3, unanswered] {
                        let (seen, actual) =
                            judge(metric.clone(), name, unanswered, dropped, rejected);
                        // Each took a microsecond longer than the one before.
                        let expected = percent as f64 / 100.0 * (DUE / 1000) as f64;
                        let most_failed = |failed, due| failed + rejected > (due + rejected) / 2;
                        if let Some(ms) = actual {
                            assert!(unanswered <= allowed);
                            assert!((ms - expected).abs() < 0.1, "{ms} {expected}");
                            assert_eq!(seen, Reading::Value(ms));
                            continue;
                        }
                        assert!(unanswered > allowed || most_failed(unanswered, DUE));
                        let (failed, sent) = (unanswered - dropped, DUE - dropped);
                        let too_many = failed * 100 > sent * (100 - percent);
                        let Reading::Value(seen) = seen else {
                            panic!("{seen:?}");
                        };
                        if too_many || most_failed(failed, sent) {
                            assert_eq!(seen, f64::INFINITY);
                        } else {
                            let slowest = (DUE - unanswered) as f64 / 1000.0;
                            assert!((seen - slowest).abs() < 0.1, "{seen} {slowest}");
                        }
                    }
                }
            }
        }
    }

    /// What the target did at the old rate says nothing about the new one.
    #[test]
    fn failures_before_a_cut_are_forgotten() {
        let now = Instant::now();
        let metric = MetricRef::Internal(InternalMetric::LatencyP99);
        let mut source = MetricSource::new(metric, now);
        let turned_down = |source: &mut MetricSource, total_errors, total_requests| {
            let summary = MetricsSummary {
                total_requests,
                total_errors,
                latency_of_all: p99_ns(Some(1_000_000)),
                ..Default::default()
            };
            let ctx = EvalContext {
                summary: &summary,
                now,
                dt: 1.0,
                rate: 100.0,
                history: &RateHistory::default(),
                delay: POLICY_TICK,
                last_increase: None,
            };
            source.read(&ctx, Some(200.0))
        };
        let outage = Reading::Value(f64::INFINITY);
        assert_eq!(turned_down(&mut source, 20, 20), outage);
        // Not enough to tell, but together with those before.
        assert_eq!(turned_down(&mut source, 6, 10), outage);
        source.rate_was_cut();
        assert_eq!(turned_down(&mut source, 6, 10), Reading::Value(1.0));
    }

    #[test]
    fn a_cut_forgets_all_failures() {
        let now = Instant::now();
        let metric = MetricRef::Internal(InternalMetric::LatencyP99);
        let mut source = MetricSource::new(metric, now);
        let mut p99 = |cut: bool, at: u64, total_requests, total_errors| {
            if cut {
                source.rate_was_cut();
            }
            let summary = MetricsSummary {
                total_requests,
                total_errors,
                latency_of_all: p99_ns(Some(10_000_000)),
                ..Default::default()
            };
            let ctx = EvalContext {
                summary: &summary,
                now: now + Duration::from_secs(at),
                dt: 1.0,
                rate: 100.0,
                history: &RateHistory::default(),
                delay: POLICY_TICK,
                last_increase: None,
            };
            source.read(&ctx, Some(200.0))
        };
        // One request per window proves little by itself.
        for at in 0..10 {
            p99(false, at, 1, 1);
        }
        assert_eq!(p99(false, 10, 1, 1), Reading::Value(f64::INFINITY));
        assert_eq!(p99(true, 11, 1, 0), Reading::Value(10.0));
    }

    #[test]
    fn requests_that_were_not_issued_say_nothing_about_the_latency() {
        let p99 = |total_requests, unanswered_count, latency_ns| {
            let not_issued_count = 5_000;
            let summary = MetricsSummary {
                total_requests,
                total_errors: not_issued_count + unanswered_count,
                unanswered_count,
                not_issued_count,
                latency_of_all: p99_ns(latency_ns),
                ..Default::default()
            };
            let metric = MetricRef::Internal(InternalMetric::LatencyP99);
            read(metric, summary, Some(200.0))
        };
        assert_eq!(p99(10_000, 0, Some(1_000_000)), Reading::Value(1.0));
        assert_eq!(p99(5_000, 0, None), Reading::Gap);
        // They do not hide that 2% of the others got no answer.
        assert_eq!(
            p99(15_000, 200, Some(1_000_000)),
            Reading::Value(f64::INFINITY)
        );
    }

    #[test]
    fn a_signal_that_is_not_a_number_is_a_gap() {
        let metric = MetricRef::External(ExternalMetricRef {
            name: "load".into(),
            direction: SignalDirection::default(),
            stale_after_ticks: 3,
            on_missing: MissingSignalBehavior::default(),
        });
        for (value, expected) in [(f64::NAN, Reading::Gap), (5.0, Reading::Value(5.0))] {
            let summary = MetricsSummary {
                external_signals: vec![("other".into(), 1.0), ("load".into(), value)],
                ..Default::default()
            };
            assert_eq!(read(metric.clone(), summary, None), expected);
        }
    }
}
