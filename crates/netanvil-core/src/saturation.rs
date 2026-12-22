//! Decides whether the client or the server limits the achieved load.

use netanvil_metrics::AggregateMetrics;
use netanvil_types::{SaturationAssessment, SaturationInfo};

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
        in_flight_drops: metrics.in_flight_drops(),
        in_flight_count: load.in_flight,
        in_flight_capacity: load.in_flight_capacity,
    };
    let client = client_is_behind(load, &info);
    let server = server_is_behind(load, metrics);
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

/// The server is behind if it fails requests or does not answer them. Judged by
/// service time, because delay inside the client says nothing about the server.
fn server_is_behind(load: &Load, metrics: &AggregateMetrics) -> bool {
    let requests = metrics.total_requests();
    let service_p99_ns = metrics.service_time_histogram().value_at_quantile(0.99);
    // Requests are only withheld because earlier ones are still unanswered.
    let withheld = ratio(
        metrics.in_flight_drops(),
        requests + metrics.in_flight_drops(),
    );
    let full = load.in_flight_capacity > 0 && load.in_flight >= load.in_flight_capacity;
    let stalled = requests == 0 && (full || metrics.abandoned_requests() > 0);

    ratio(metrics.total_errors(), requests) > 0.05
        || service_p99_ns > 5_000_000_000
        || withheld > 0.01
        || stalled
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
        snapshot.in_flight_drops = drops;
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
}
