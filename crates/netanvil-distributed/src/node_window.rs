//! From the agents' reports to what happened since the last ones.
//!
//! Agents report running totals. The rate controller needs the latest window: in
//! totals, a target that stops answering keeps looking fine, and one burst of
//! errors keeps looking bad.

use std::collections::HashMap;
use std::time::Duration;

use netanvil_metrics::histogram::quantile_ns;
use netanvil_metrics::LatencyHistograms;
use netanvil_proto::cluster::{Counts, WindowReport};
use netanvil_types::config::SignalAggregation;
use netanvil_types::{MetricsSummary, NodeId, ResponseSignalConfig};

/// Turns reports into a [`MetricsSummary`] per control interval.
pub struct NodeWindows {
    nodes: HashMap<NodeId, Node>,
    signals: Vec<ResponseSignalConfig>,
}

struct Node {
    last: WindowReport,
    latest: NodeWindow,
}

/// What a node did between its last two different reports.
#[derive(Debug, Clone, Default)]
pub struct NodeWindow {
    pub request_rate: f64,
    pub send_bps: f64,
    pub recv_bps: f64,
    pub histograms: LatencyHistograms,
}

impl NodeWindows {
    /// `signals` are the response headers that the agents extract.
    pub fn new(signals: Vec<ResponseSignalConfig>) -> Self {
        Self {
            nodes: HashMap::new(),
            signals,
        }
    }

    /// The latest window of a node.
    pub fn of(&self, id: &NodeId) -> Option<&NodeWindow> {
        self.nodes.get(id).map(|n| &n.latest)
    }

    /// Leave a node that does not generate load any more out of the rates.
    pub fn remove(&mut self, id: &NodeId) {
        self.nodes.remove(id);
    }

    /// Summarize what the nodes did since their last reports, given the ones
    /// that were received now. `None` if nothing new was reported.
    ///
    /// A report that was seen before, or that is older, contains nothing new. A
    /// node without a new report is assumed to go on as before, but adds no
    /// requests: its next report will contain them.
    pub fn advance<'a>(
        &mut self,
        reports: impl IntoIterator<Item = (&'a NodeId, &'a WindowReport)>,
    ) -> Option<MetricsSummary> {
        let mut counts = Counts::default();
        let mut histograms = LatencyHistograms::default();
        let mut length = Duration::ZERO;
        let mut signals: Vec<Signal> = self.signals.iter().map(|_| Signal::default()).collect();
        let mut any = false;
        for (id, report) in reports {
            let nothing = WindowReport::default();
            let last = self.nodes.get(id).map_or(&nothing, |n| &n.last);
            if report.seq <= last.seq {
                continue;
            }
            any = true;
            let added = report.totals.since(last.totals);
            let new_samples = report.histograms.since(&last.histograms);
            let (Some(added), Some(new_samples)) = (added, new_samples) else {
                tracing::warn!(node = %id, "ignoring a report whose totals have decreased");
                continue;
            };
            let secs = (report.elapsed_secs - last.elapsed_secs).max(1e-3);
            length = length.max(Duration::try_from_secs_f64(secs).unwrap_or_default());
            for (signal, config) in signals.iter_mut().zip(&self.signals) {
                let name = config.signal_name();
                if let Some(now) = report.signals.get(name) {
                    let before = last.signals.get(name).copied().unwrap_or_default();
                    if now.count > before.count {
                        signal.sum += now.sum - before.sum;
                        signal.count += now.count - before.count;
                        signal.max = Some(signal.max.map_or(now.max, |m| m.max(now.max)));
                        signal.last = now.last;
                    }
                }
            }
            counts += added;
            histograms.merge(&new_samples);
            let latest = NodeWindow {
                request_rate: added.requests as f64 / secs,
                send_bps: added.bytes_sent as f64 / secs,
                recv_bps: added.bytes_received as f64 / secs,
                histograms: new_samples,
            };
            let last = report.clone();
            self.nodes.insert(id.clone(), Node { last, latest });
        }
        if !any {
            return None;
        }

        let sum = |f: fn(&NodeWindow) -> f64| self.nodes.values().map(|n| f(&n.latest)).sum();
        let (response, service) = (&histograms.response_time, &histograms.service_time);
        Some(MetricsSummary {
            total_requests: counts.requests,
            total_errors: counts.errors,
            error_rate: counts.errors as f64 / counts.requests.max(1) as f64,
            request_rate: sum(|n| n.request_rate),
            latency_p50_ns: quantile_ns(response, 0.5),
            latency_p90_ns: quantile_ns(response, 0.9),
            latency_p99_ns: quantile_ns(response, 0.99),
            service_time_p50_ns: quantile_ns(service, 0.5),
            service_time_p90_ns: quantile_ns(service, 0.9),
            service_time_p99_ns: quantile_ns(service, 0.99),
            window_duration: length,
            bytes_sent: counts.bytes_sent,
            bytes_received: counts.bytes_received,
            throughput_send_bps: Some(sum(|n| n.send_bps)),
            throughput_recv_bps: Some(sum(|n| n.recv_bps)),
            external_signals: self
                .signals
                .iter()
                .zip(signals)
                .filter_map(|(config, s)| Some((config.signal_name().into(), s.value(config)?)))
                .collect(),
            timeout_count: counts.timeouts,
            generator_errors: counts.generator_errors,
            in_flight_drops: counts.in_flight_drops,
            in_flight: Some(self.nodes.values().map(|n| n.last.in_flight).sum()),
        })
    }
}

/// New values of a response signal, of all nodes.
#[derive(Default)]
struct Signal {
    sum: f64,
    count: u64,
    max: Option<f64>,
    last: f64,
}

impl Signal {
    fn value(&self, config: &ResponseSignalConfig) -> Option<f64> {
        let max = self.max?;
        Some(match config.aggregation {
            SignalAggregation::Mean => self.sum / self.count as f64,
            SignalAggregation::Max => max,
            SignalAggregation::Last => self.last,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_proto::cluster::SignalReport;

    /// Totals after `seq` seconds. All latencies so far were `ms`.
    fn report(seq: u64, requests: u64, errors: u64, ms: u64) -> WindowReport {
        let mut report = WindowReport {
            seq,
            elapsed_secs: seq as f64,
            totals: Counts {
                requests,
                errors,
                timeouts: errors / 2,
                generator_errors: 1,
                in_flight_drops: seq,
                bytes_sent: requests * 10,
                bytes_received: requests * 100,
            },
            in_flight: 7,
            ..Default::default()
        };
        for h in [
            &mut report.histograms.response_time,
            &mut report.histograms.service_time,
        ] {
            h.record_n(ms * 1_000_000, requests).unwrap();
        }
        report
    }

    fn id(name: &str) -> NodeId {
        NodeId(name.into())
    }

    fn advance(
        windows: &mut NodeWindows,
        reports: &[(&str, &WindowReport)],
    ) -> Option<MetricsSummary> {
        let reports: Vec<_> = reports.iter().map(|(name, r)| (id(name), *r)).collect();
        windows.advance(reports.iter().map(|(id, r)| (id, *r)))
    }

    fn windows() -> NodeWindows {
        NodeWindows::new(Vec::new())
    }

    /// (requests, errors, timeouts) of a summary.
    fn counts(s: &MetricsSummary) -> (u64, u64, u64) {
        (s.total_requests, s.total_errors, s.timeout_count)
    }

    /// After a missed report, a window is longer than those of the others.
    #[test]
    fn the_longest_window_counts() {
        for (a, b) in [(5, 2), (2, 5)] {
            let mut windows = windows();
            let (a, b) = (report(a, 10, 0, 20), report(b, 10, 0, 20));
            let sum = advance(&mut windows, &[("a", &a), ("b", &b)]).unwrap();
            assert_eq!(sum.window_duration, Duration::from_secs(5));
        }
    }

    #[test]
    fn only_what_is_new_counts() {
        let mut windows = windows();
        let first = advance(
            &mut windows,
            &[("a", &report(2, 100, 10, 20)), ("b", &report(2, 50, 0, 20))],
        )
        .unwrap();
        assert_eq!(counts(&first), (150, 10, 5));
        assert_eq!(first.request_rate, 75.0);
        assert_eq!(first.generator_errors, 2);
        let second = advance(
            &mut windows,
            &[("a", &report(4, 180, 10, 20)), ("b", &report(5, 80, 4, 20))],
        )
        .unwrap();
        assert_eq!(counts(&second), (110, 4, 2));
        // Each over the time that the agent has measured.
        assert_eq!(second.request_rate, 50.0);
        assert_eq!(second.throughput_send_bps, Some(500.0));
        assert_eq!(second.throughput_recv_bps, Some(5000.0));
        assert_eq!(second.window_duration, Duration::from_secs(3));
        assert_eq!(second.error_rate, 4.0 / 110.0);
        assert_eq!(second.in_flight_drops, 5);
        assert_eq!(second.generator_errors, 0);
        assert_eq!(second.in_flight, Some(14));
    }

    /// One percent of all requests is slow. Neither the worst node's percentile
    /// nor the average of both would be right.
    #[test]
    fn percentiles_are_those_of_all_requests_together() {
        let mut windows = windows();
        let fast = report(1, 99_900, 0, 10);
        let slow = report(1, 100, 0, 1000);
        let both = advance(&mut windows, &[("a", &fast), ("b", &slow)]).unwrap();
        let ms = |ns: Option<u64>| (ns.unwrap() as f64 / 1e6).round();
        assert_eq!(ms(both.latency_p99_ns), 10.0);
        assert_eq!(ms(both.service_time_p99_ns), 10.0);
        let own = quantile_ns(&windows.of(&id("b")).unwrap().histograms.response_time, 0.5);
        assert_eq!(ms(own), 1000.0);
        // The slow requests of the first window are not in the second.
        let mut later = report(2, 100, 0, 1000);
        later.totals.requests += 1;
        later.histograms.response_time.record(30_000_000).unwrap();
        let next = advance(&mut windows, &[("b", &later)]).unwrap();
        assert_eq!(ms(next.latency_p50_ns), 30.0);
        assert_eq!(next.service_time_p50_ns, None);
    }

    #[test]
    fn repeated_and_outdated_reports_are_no_news() {
        let mut windows = windows();
        assert!(advance(&mut windows, &[]).is_none());
        advance(&mut windows, &[("a", &report(2, 100, 0, 20))]);
        assert!(advance(&mut windows, &[("a", &report(2, 100, 0, 20))]).is_none());
        assert!(advance(&mut windows, &[("a", &report(1, 60, 0, 20))]).is_none());
        // A new window in which nothing completed is news.
        let stalled = advance(&mut windows, &[("a", &report(3, 100, 0, 20))]).unwrap();
        assert_eq!(counts(&stalled), (0, 0, 0));
        assert_eq!((stalled.error_rate, stalled.latency_p99_ns), (0.0, None));
        assert_eq!(stalled.request_rate, 0.0);
        assert_eq!(stalled.in_flight, Some(7), "but requests are waiting");
    }

    #[test]
    fn a_missed_report_loses_nothing_and_a_removed_node_is_gone() {
        let mut windows = windows();
        advance(
            &mut windows,
            &[
                ("a", &report(1, 100, 0, 20)),
                ("b", &report(1, 100, 0, 500)),
            ],
        );
        let without_b = advance(&mut windows, &[("a", &report(2, 200, 0, 20))]).unwrap();
        assert_eq!(counts(&without_b), (100, 0, 0));
        assert_eq!(without_b.request_rate, 200.0, "b is assumed to go on");
        let ms = |ns: Option<u64>| (ns.unwrap() as f64 / 1e6).round();
        assert_eq!(ms(without_b.latency_p99_ns), 20.0);
        let back = advance(
            &mut windows,
            &[
                ("a", &report(3, 300, 0, 20)),
                ("b", &report(3, 300, 0, 500)),
            ],
        )
        .unwrap();
        assert_eq!(counts(&back), (300, 0, 0));
        assert_eq!(back.request_rate, 200.0);

        windows.remove(&id("b"));
        let alone = advance(&mut windows, &[("a", &report(4, 400, 0, 20))]).unwrap();
        assert_eq!((alone.request_rate, alone.in_flight), (100.0, Some(7)));
    }

    #[test]
    fn response_signals_are_combined_as_configured() {
        let signal = |name: &str, aggregation| ResponseSignalConfig {
            header: name.into(),
            signal_name: None,
            aggregation,
        };
        let mut windows = NodeWindows::new(vec![
            signal("mean", SignalAggregation::Mean),
            signal("max", SignalAggregation::Max),
            signal("last", SignalAggregation::Last),
        ]);
        let with = |seq, sum, count, max, last| {
            let mut report = report(seq, 10 * seq, 0, 20);
            for name in ["mean", "max", "last"] {
                let values = SignalReport {
                    sum,
                    count,
                    max,
                    last,
                };
                report.signals.insert(name.into(), values);
            }
            report
        };
        let (a, b) = (with(1, 100.0, 1, 100.0, 100.0), with(1, 0.0, 9, 5.0, -5.0));
        let all = advance(&mut windows, &[("a", &a), ("b", &b)]).unwrap();
        let expected = [("mean", 10.0), ("max", 100.0), ("last", -5.0)];
        assert_eq!(all.external_signals, expected.map(|(n, v)| (n.into(), v)));
        // Only `b` has new values.
        let (a, b) = (with(2, 100.0, 1, 100.0, 100.0), with(2, 6.0, 11, 4.0, 2.0));
        let next = advance(&mut windows, &[("a", &a), ("b", &b)]).unwrap();
        let expected = [("mean", 3.0), ("max", 4.0), ("last", 2.0)];
        assert_eq!(next.external_signals, expected.map(|(n, v)| (n.into(), v)));
    }
}
