//! What each worker did, for whoever looks for the one that is in trouble.
//!
//! The aggregates of a test do not say which worker something comes from. Keeping an
//! aggregate for each would take half a megabyte of histograms per worker, so there
//! are only sums, and the p99 of the latest report.

use netanvil_types::{ConnectionUse, Counts, MetricsSnapshot};

use crate::histogram::quantile_ns;

/// What one worker did in a while.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkerWindow {
    /// What became of its requests, those of the warmup included.
    pub counts: Counts,
    /// Requests that the timer thread dropped because this worker was too far
    /// behind to take them.
    pub dropped: u64,
    /// How long requests waited, by the reason. See `SaturationInfo`.
    pub timer_delay_sum_ns: u64,
    pub worker_delay_sum_ns: u64,
    pub task_delay_sum_ns: u64,
    pub longest_delay_ns: u64,
    /// Requests that started more than a millisecond late.
    pub delayed: u64,
    /// How long it polled for the next due time, and how long it was there.
    pub spin_ns: u64,
    pub worker_ns: u64,
    /// p99 of its latest report. One with much fewer requests than the one before
    /// does not count, as it says little.
    pub response_p99_ns: Option<u64>,
    pub service_p99_ns: Option<u64>,
    /// How many requests they are about.
    pub samples: u64,
    /// `None` if it has not reported.
    pub in_flight: Option<u64>,
    /// 0 = unlimited.
    pub in_flight_capacity: u64,
    /// How its connections were used when it reported, if that is known.
    pub connections: Option<ConnectionUse>,
}

impl WorkerWindow {
    /// Add what the worker has just reported.
    pub fn add(&mut self, report: &MetricsSnapshot) {
        self.counts += report.counts;
        self.timer_delay_sum_ns += report.timer_delay_sum_ns;
        self.worker_delay_sum_ns += report.worker_delay_sum_ns;
        self.task_delay_sum_ns += report.task_delay_sum_ns;
        self.longest_delay_ns = self.longest_delay_ns.max(report.total_delay_max_ns);
        self.delayed += report.total_delay_count_over_1ms;
        self.spin_ns += report.spin_ns;
        self.worker_ns += report.worker_ns;
        self.in_flight = Some(report.in_flight_count);
        self.connections = report.connections;
        self.in_flight_capacity = report.in_flight_capacity;
        let samples = report.latency_histogram.len();
        if self.is_enough(samples) {
            self.samples = samples;
            self.response_p99_ns = quantile_ns(&report.latency_histogram, 0.99);
            self.service_p99_ns = quantile_ns(&report.service_time_histogram, 0.99);
        }
    }

    /// Add what the same worker did after this.
    pub fn merge(&mut self, later: &Self) {
        self.counts += later.counts;
        self.dropped += later.dropped;
        self.timer_delay_sum_ns += later.timer_delay_sum_ns;
        self.worker_delay_sum_ns += later.worker_delay_sum_ns;
        self.task_delay_sum_ns += later.task_delay_sum_ns;
        self.longest_delay_ns = self.longest_delay_ns.max(later.longest_delay_ns);
        self.delayed += later.delayed;
        self.spin_ns += later.spin_ns;
        self.worker_ns += later.worker_ns;
        if later.in_flight.is_some() {
            self.in_flight = later.in_flight;
            self.connections = later.connections;
            self.in_flight_capacity = later.in_flight_capacity;
        }
        if self.is_enough(later.samples) {
            self.samples = later.samples;
            self.response_p99_ns = later.response_p99_ns;
            self.service_p99_ns = later.service_p99_ns;
        }
    }

    fn is_enough(&self, samples: u64) -> bool {
        samples > 0 && samples * 2 >= self.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HdrMetricsCollector;
    use netanvil_types::{ExecutionResult, MetricsCollector};
    use std::time::{Duration, Instant};

    /// Requests that all took `ms`, and started that late.
    fn report(requests: u64, ms: u64, late: Duration) -> MetricsSnapshot {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        let due = Instant::now();
        for request_id in 0..requests {
            collector.record(&ExecutionResult {
                request_id,
                intended_time: due,
                sent_time: due,
                dispatch_time: due + late,
                actual_time: due + late,
                timing: netanvil_types::TimingBreakdown {
                    total: Duration::from_millis(ms),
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
        let mut report = collector.snapshot();
        report.in_flight_count = requests / 10;
        report.connections = Some(ConnectionUse {
            open: requests / 10,
            ..Default::default()
        });
        report
    }

    fn is_about(ns: Option<u64>, ms: f64) -> bool {
        ns.is_some_and(|ns| (ns as f64 / 1e6 / ms - 1.0).abs() < 0.01)
    }

    #[test]
    fn sums_add_up_and_the_latest_report_has_the_say_about_latency() {
        let mut window = WorkerWindow::default();
        window.add(&report(100, 20, Duration::from_millis(5)));
        window.add(&report(80, 30, Duration::ZERO));
        assert_eq!((window.counts.requests, window.delayed), (180, 100));
        assert_eq!(window.worker_delay_sum_ns, 100 * 5_000_000);
        assert_eq!(window.longest_delay_ns, 5_000_000);
        assert_eq!(window.in_flight, Some(8));
        assert_eq!(window.connections.unwrap().open, 8);
        assert!(is_about(window.response_p99_ns, 30.0), "{window:?}");

        // The rest of a test can be a handful of requests, or none.
        window.add(&report(2, 900, Duration::ZERO));
        window.add(&report(0, 0, Duration::ZERO));
        assert!(is_about(window.response_p99_ns, 30.0), "{window:?}");
        assert_eq!((window.counts.requests, window.in_flight), (182, Some(0)));
    }

    /// An agent adds up windows until its leader asks.
    #[test]
    fn windows_are_added_like_reports() {
        let (first, second) = (
            report(100, 20, Duration::from_millis(5)),
            report(90, 40, Duration::from_millis(2)),
        );
        let mut together = WorkerWindow::default();
        together.add(&first);
        together.add(&second);

        let mut one = WorkerWindow::default();
        one.add(&first);
        let mut other = WorkerWindow::default();
        other.add(&second);
        one.merge(&other);
        assert_eq!(one, together);

        // One in which nothing was reported changes nothing but the drops.
        one.merge(&WorkerWindow {
            dropped: 3,
            ..Default::default()
        });
        together.dropped = 3;
        assert_eq!(one, together);
    }

    #[test]
    fn without_requests_there_is_no_latency() {
        let mut window = WorkerWindow::default();
        assert_eq!(window.in_flight, None);
        window.add(&report(0, 0, Duration::ZERO));
        assert_eq!((window.response_p99_ns, window.in_flight), (None, Some(0)));
    }
}
