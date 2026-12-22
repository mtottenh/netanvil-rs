//! Reading one metric out of a `MetricsSummary`, including its absence.

use std::time::Instant;

use netanvil_types::{
    InternalMetric, MetricRef, MetricsSummary, MissingSignalBehavior, SignalDirection, POLICY_TICK,
};

use super::constraint::EvalContext;

/// Bytes per second in one Mbps.
const BYTES_PER_MBIT: f64 = 125_000.0;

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
}

impl MetricSource {
    pub fn new(metric: MetricRef, now: Instant) -> Self {
        Self {
            metric,
            last_seen: now,
        }
    }

    pub fn direction(&self) -> SignalDirection {
        match &self.metric {
            MetricRef::External(ext) => ext.direction,
            MetricRef::Internal(_) => SignalDirection::HigherIsWorse,
        }
    }

    pub fn reset_age(&mut self, now: Instant) {
        self.last_seen = now;
    }

    pub fn read(&mut self, ctx: &EvalContext) -> Reading {
        let value = match &self.metric {
            MetricRef::Internal(metric) => internal(metric, ctx.summary, ctx.rate),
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

fn internal(metric: &InternalMetric, s: &MetricsSummary, rate: f64) -> Option<f64> {
    match metric {
        InternalMetric::LatencyP50 => latency_ms(s, s.latency_p50_ns, 0.50),
        InternalMetric::LatencyP90 => latency_ms(s, s.latency_p90_ns, 0.90),
        InternalMetric::LatencyP99 => latency_ms(s, s.latency_p99_ns, 0.99),
        InternalMetric::ErrorRate => (s.total_requests > 0).then_some(s.error_rate * 100.0),
        InternalMetric::TimeoutFraction => {
            (s.total_requests > 0).then(|| s.timeout_count as f64 / s.total_requests as f64)
        }
        InternalMetric::InFlightDropFraction => {
            let attempted = rate * s.window_duration.as_secs_f64();
            (attempted > 0.0).then(|| s.in_flight_drops as f64 / attempted)
        }
        InternalMetric::ThroughputSend => s.throughput_send_bps.map(|v| v / BYTES_PER_MBIT),
        InternalMetric::ThroughputRecv => s.throughput_recv_bps.map(|v| v / BYTES_PER_MBIT),
    }
}

/// Requests that time out have no recorded latency. When they are more than the
/// part of the distribution above the percentile, the percentile itself lies
/// among them: it is longer than the timeout, not what the survivors show.
fn latency_ms(s: &MetricsSummary, recorded_ns: Option<u64>, quantile: f64) -> Option<f64> {
    if s.timeout_count as f64 > s.total_requests as f64 * (1.0 - quantile) {
        return Some(f64::INFINITY);
    }
    recorded_ns.map(|ns| ns as f64 / 1e6)
}
