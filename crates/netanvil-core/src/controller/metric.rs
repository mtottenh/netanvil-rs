//! Reading one metric out of a `MetricsSummary`, including its absence.

use std::time::Instant;

use netanvil_types::{
    InternalMetric, MetricRef, MissingSignalBehavior, SignalDirection, POLICY_TICK,
};

use super::constraint::EvalContext;
use super::evidence::Evidence;

/// Bytes per second in one Mbps.
const BYTES_PER_MBIT: f64 = 125_000.0;
/// The fraction of requests above which the others are not typical any more.
const MAJORITY: f64 = 0.5;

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
    last_seen: Instant,
    failures: Failures,
}

/// Failure counts, for metrics that depend on them.
#[derive(Default)]
struct Failures {
    evidence: Evidence,
    /// Requests without service, to tell whether they are the majority.
    majority: Evidence,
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
            last_seen: now,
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
        self.last_seen = now;
        self.failures.clear();
    }

    /// The rate was reduced: failures counted so far belong to the old rate.
    pub fn rate_was_cut(&mut self) {
        self.failures.clear();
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
        if let Some(value) = value.filter(|v| !v.is_nan()) {
            self.last_seen = ctx.now;
            return Reading::Value(value);
        }
        match &self.metric {
            // The arbiter deals with a target that stops completing requests.
            MetricRef::Internal(_) => Reading::Gap,
            MetricRef::External(ext) => {
                let patience = POLICY_TICK * ext.stale_after_ticks;
                if ctx.now.duration_since(self.last_seen) > patience {
                    Reading::Lost(ext.on_missing)
                } else {
                    Reading::Gap
                }
            }
        }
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
        InternalMetric::LatencyP50 => latency_ms(ctx, s.latency_p50_ns, 0.50, failures),
        InternalMetric::LatencyP90 => latency_ms(ctx, s.latency_p90_ns, 0.90, failures),
        InternalMetric::LatencyP99 => latency_ms(ctx, s.latency_p99_ns, 0.99, failures),
        InternalMetric::ErrorRate => {
            // A request that could not be generated was due and failed.
            let ungenerated = s.generator_errors as f64;
            fraction(
                s.error_rate.unwrap_or(0.0) * total + ungenerated,
                total + ungenerated,
                100.0,
            )
        }
        InternalMetric::TimeoutFraction => fraction(s.timeout_count as f64, total, 1.0),
        InternalMetric::InFlightDropFraction => {
            let attempted = ctx.rate * s.window_duration.as_secs_f64();
            fraction(s.in_flight_drops as f64, attempted, 1.0)
        }
        InternalMetric::ThroughputSend => s.throughput_send_bps.map(|v| v / BYTES_PER_MBIT),
        InternalMetric::ThroughputRecv => s.throughput_recv_bps.map(|v| v / BYTES_PER_MBIT),
    }
}

/// Requests that got no answer have no recorded latency. When they are more than
/// the part of the distribution above the percentile, the percentile itself lies
/// among them: it is longer than any limit, not what the survivors show.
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
    recorded_ns: Option<u64>,
    quantile: f64,
    failures: &mut Failures,
) -> Option<f64> {
    let s = ctx.summary;
    let total = s.total_requests.saturating_sub(s.not_issued_count);
    if total > 0 {
        let tail = 1.0 - quantile;
        let without_service = s.total_errors.saturating_sub(s.not_issued_count);
        let exceeds = |evidence: &mut Evidence, failed: u64, limit: f64| {
            evidence.judge(ctx.now, failed as f64, total as f64, limit) > limit
        };
        // Both keep their history up to date.
        let most = exceeds(&mut failures.majority, without_service, MAJORITY);
        let tail = exceeds(&mut failures.evidence, s.unanswered_count, tail);
        if most || tail {
            return Some(f64::INFINITY);
        }
    }
    recorded_ns.map(|ns| ns as f64 / 1e6)
}

#[cfg(test)]
mod tests {
    use netanvil_types::{ExternalMetricRef, MetricsSummary};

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
                latency_p99_ns: latency_ms.map(|ms| ms * 1_000_000),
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
                latency_p99_ns: Some(1_000_000),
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
    fn requests_that_were_not_issued_say_nothing_about_the_latency() {
        let p99 = |total_requests, unanswered_count, latency_p99_ns| {
            let not_issued_count = 5_000;
            let summary = MetricsSummary {
                total_requests,
                total_errors: not_issued_count + unanswered_count,
                unanswered_count,
                not_issued_count,
                latency_p99_ns,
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
