//! From the agents' reports to what happened since the last one.
//!
//! Agents report how many requests they have completed since their test began.
//! The rate controller needs the counts of the latest window: in cumulative
//! ones, a target that stops answering keeps looking fine, and one burst of
//! errors keeps looking bad.

use std::collections::HashMap;
use std::time::Duration;

use netanvil_types::{MetricsSummary, NodeId, RemoteMetrics};

/// Cumulative counters of one report.
#[derive(Clone, Copy, Default)]
struct Totals {
    requests: u64,
    errors: u64,
    timeouts: u64,
}

impl Totals {
    fn of(report: &RemoteMetrics) -> Self {
        Self {
            requests: report.total_requests,
            errors: report.total_errors,
            timeouts: report.timeout_count,
        }
    }

    /// What was added since `earlier`. If a counter went backwards, the agent
    /// has started over, and everything it now has is new.
    fn since(self, earlier: Self) -> Self {
        let restarted = self.requests < earlier.requests
            || self.errors < earlier.errors
            || self.timeouts < earlier.timeouts;
        if restarted {
            return self;
        }
        Self {
            requests: self.requests - earlier.requests,
            errors: self.errors - earlier.errors,
            timeouts: self.timeouts - earlier.timeouts,
        }
    }
}

/// Turns reports of cumulative counters into a [`MetricsSummary`] per window.
#[derive(Default)]
pub struct NodeWindows {
    /// The last report of each node that took part in the last window.
    last: HashMap<NodeId, Totals>,
    started: bool,
}

impl NodeWindows {
    /// Close the window of length `elapsed` and summarize what the nodes did in
    /// it. `reports` are those received at its end; a node without one is not
    /// part of the summary.
    ///
    /// A node that was missing before only contributes from its second report on:
    /// its counters have run on meanwhile, and cover more than this window.
    pub fn advance<'a>(
        &mut self,
        reports: impl IntoIterator<Item = &'a RemoteMetrics>,
        elapsed: Duration,
    ) -> MetricsSummary {
        let mut sum = Totals::default();
        let mut now = HashMap::new();
        let mut in_flight = None;
        let mut summary = MetricsSummary {
            window_duration: elapsed,
            // Agents do not report these.
            throughput_send_bps: None,
            throughput_recv_bps: None,
            ..Default::default()
        };
        for report in reports {
            let totals = Totals::of(report);
            now.insert(report.node_id.clone(), totals);
            // An agent with no capacity has not reported any metrics yet.
            if report.in_flight_capacity > 0 {
                *in_flight.get_or_insert(0) += report.in_flight_count;
            }
            // These two already describe the agent's latest window.
            summary.request_rate += report.current_rps;
            summary.in_flight_drops += report.in_flight_drops;

            let before = match self.last.get(&report.node_id) {
                Some(before) => *before,
                // All counters start at zero with the test.
                None if !self.started => Totals::default(),
                None => continue,
            };
            let added = totals.since(before);
            sum.requests += added.requests;
            sum.errors += added.errors;
            sum.timeouts += added.timeouts;
            if added.requests > 0 {
                // Percentiles cannot be combined; the worst node is an upper
                // bound. Without new requests, they are those of an old window.
                worst(&mut summary.latency_p50_ns, report.latency_p50_ms);
                worst(&mut summary.latency_p90_ns, report.latency_p90_ms);
                worst(&mut summary.latency_p99_ns, report.latency_p99_ms);
            }
        }
        self.last = now;
        self.started = true;

        summary.total_requests = sum.requests;
        summary.total_errors = sum.errors;
        summary.timeout_count = sum.timeouts;
        summary.in_flight = in_flight;
        if sum.requests > 0 {
            summary.error_rate = sum.errors as f64 / sum.requests as f64;
        }
        summary
    }
}

/// Agents report 0 ms when no latency was recorded.
fn worst(worst_ns: &mut Option<u64>, ms: f64) {
    if ms > 0.0 {
        *worst_ns = (*worst_ns).max(Some((ms * 1e6) as u64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(3);

    fn report(id: &str, requests: u64, errors: u64, timeouts: u64, p99_ms: f64) -> RemoteMetrics {
        RemoteMetrics {
            node_id: NodeId(id.into()),
            current_rps: 10.0,
            target_rps: 10.0,
            total_requests: requests,
            total_errors: errors,
            error_rate: 0.5, // since the start: must not be used
            latency_p50_ms: p99_ms / 2.0,
            latency_p90_ms: p99_ms,
            latency_p99_ms: p99_ms,
            timeout_count: timeouts,
            generator_errors: 0,
            in_flight_drops: 1,
            in_flight_count: 7,
            in_flight_capacity: 100,
        }
    }

    /// (requests, errors, timeouts) of a summary.
    fn counts(s: &MetricsSummary) -> (u64, u64, u64) {
        (s.total_requests, s.total_errors, s.timeout_count)
    }

    #[test]
    fn counts_are_those_of_the_window() {
        let mut windows = NodeWindows::default();
        let first = windows.advance(
            &[report("a", 100, 10, 5, 20.0), report("b", 50, 0, 0, 30.0)],
            WINDOW,
        );
        assert_eq!(counts(&first), (150, 10, 5));
        assert_eq!(first.window_duration, WINDOW);
        let second = windows.advance(
            &[report("a", 180, 10, 5, 20.0), report("b", 70, 4, 1, 30.0)],
            WINDOW,
        );
        assert_eq!(counts(&second), (100, 4, 1));
        assert_eq!(second.error_rate, 0.04);
        assert_eq!(second.latency_p99_ns, Some(30_000_000));
        assert_eq!(second.latency_p50_ns, Some(15_000_000));
        // These are not cumulative in the reports.
        assert_eq!(second.request_rate, 20.0);
        assert_eq!(second.in_flight_drops, 2);
        assert_eq!(second.in_flight, Some(14));
    }

    #[test]
    fn a_window_without_completions_has_no_latency() {
        let mut windows = NodeWindows::default();
        let reports = [report("a", 100, 10, 5, 20.0)];
        windows.advance(&reports, WINDOW);
        let stalled = windows.advance(&reports, WINDOW);
        assert_eq!(counts(&stalled), (0, 0, 0));
        assert_eq!(stalled.error_rate, 0.0);
        assert_eq!(stalled.latency_p99_ns, None);
        assert_eq!(stalled.in_flight, Some(7), "but requests are waiting");
    }

    #[test]
    fn a_restarted_agent_counts_from_zero() {
        let mut windows = NodeWindows::default();
        windows.advance(&[report("a", 1000, 100, 50, 20.0)], WINDOW);
        let restarted = windows.advance(&[report("a", 30, 3, 1, 20.0)], WINDOW);
        assert_eq!(counts(&restarted), (30, 3, 1));
        // Also if the new counter has already passed the old one in part.
        windows.advance(&[report("b", 10, 9, 0, 20.0)], WINDOW);
        windows.advance(&[report("b", 10, 9, 0, 20.0)], WINDOW);
        let restarted = windows.advance(&[report("b", 40, 1, 0, 20.0)], WINDOW);
        assert_eq!(counts(&restarted), (40, 1, 0));
    }

    #[test]
    fn a_lost_node_is_left_out_and_returns_with_its_second_report() {
        let mut windows = NodeWindows::default();
        let a = |n| report("a", n, 0, 0, 20.0);
        let b = |n| report("b", n, n, n, 500.0);
        windows.advance(&[a(100), b(100)], WINDOW);
        let without = windows.advance(&[a(200)], WINDOW);
        assert_eq!(counts(&without), (100, 0, 0));
        assert_eq!(without.latency_p99_ns, Some(20_000_000));
        assert_eq!(without.in_flight, Some(7));
        // 900 requests in the time it was away do not belong to this window.
        let back = windows.advance(&[a(300), b(1000)], WINDOW);
        assert_eq!(counts(&back), (100, 0, 0));
        let again = windows.advance(&[a(400), b(1010)], WINDOW);
        assert_eq!(counts(&again), (110, 10, 10));
    }

    #[test]
    fn requests_in_flight_are_unknown_until_reported() {
        let mut windows = NodeWindows::default();
        let mut silent = report("a", 0, 0, 0, 0.0);
        silent.in_flight_count = 0;
        silent.in_flight_capacity = 0;
        let summary = windows.advance(&[silent], WINDOW);
        assert_eq!(summary.in_flight, None);
        assert_eq!(summary.latency_p99_ns, None);
        assert_eq!(windows.advance(&[], WINDOW).in_flight, None);
    }
}
