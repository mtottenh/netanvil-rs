//! From measurements to what a rate controller gets to see. The same for a
//! node, which merges its cores, and for a leader, which merges its nodes.

use std::time::Duration;

use netanvil_types::{Counts, MetricsSummary, ResponseSignalConfig, SignalValues};

use crate::histogram::{quantile_ns, LatencyHistograms};

/// Summarize a window. What is not measured by counts and histograms (external
/// signals, requests in flight) is left for the caller.
pub fn summarize(
    counts: &Counts,
    histograms: &LatencyHistograms,
    length: Duration,
) -> MetricsSummary {
    let secs = length.as_secs_f64().max(0.001);
    let (response, service) = (&histograms.response_time, &histograms.service_time);
    MetricsSummary {
        total_requests: counts.requests,
        total_errors: counts.errors,
        error_rate: counts.error_rate(),
        request_rate: counts.requests as f64 / secs,
        latency_p50_ns: quantile_ns(response, 0.50),
        latency_p90_ns: quantile_ns(response, 0.90),
        latency_p99_ns: quantile_ns(response, 0.99),
        service_time_p50_ns: quantile_ns(service, 0.50),
        service_time_p90_ns: quantile_ns(service, 0.90),
        service_time_p99_ns: quantile_ns(service, 0.99),
        window_duration: length,
        bytes_sent: counts.bytes_sent,
        bytes_received: counts.bytes_received,
        throughput_send_bps: Some(counts.bytes_sent as f64 / secs),
        throughput_recv_bps: Some(counts.bytes_received as f64 / secs),
        external_signals: Vec::new(),
        timeout_count: counts.timeouts,
        unanswered_count: counts.unanswered,
        not_issued_count: counts.not_issued,
        generator_errors: counts.generator_errors,
        in_flight_drops: counts.in_flight_drops,
        in_flight: None,
    }
}

/// The value of each configured signal that has been received.
pub fn aggregate_signals<'a, T: PartialOrd + Copy + 'a>(
    configs: &[ResponseSignalConfig],
    values: impl Fn(&str) -> Option<&'a SignalValues<T>>,
) -> Vec<(String, f64)> {
    let mut signals = Vec::new();
    for config in configs {
        let name = config.signal_name();
        if let Some(values) = values(name) {
            signals.push((name.to_string(), values.aggregate(config.aggregation)));
        }
    }
    signals
}
