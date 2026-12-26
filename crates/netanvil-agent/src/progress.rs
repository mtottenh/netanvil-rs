//! Running totals of a test, for reports to its leader.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use netanvil_core::{AggregateMetrics, LatencyHistograms, ProgressUpdate};
use netanvil_proto::cluster::{Counts, SignalReport, WindowReport};
use netanvil_types::{HeaderCounts, PacketCounterDeltas, SignalValues};

/// Written on the test's thread, read by the server.
#[derive(Clone, Default, Debug)]
pub(crate) struct Progress(Arc<Mutex<WindowReport>>);

impl Progress {
    /// `None` until the first window has ended.
    pub fn latest(&self) -> Option<WindowReport> {
        let report = self.0.lock().unwrap();
        (report.seq > 0).then(|| report.clone())
    }

    pub fn recorder(&self) -> Recorder {
        Recorder {
            published: self.clone(),
            window: RefCell::default(),
        }
    }
}

/// Puts together what the engine tells about a window in two callbacks, so that
/// a report never shows half a window.
pub(crate) struct Recorder {
    published: Progress,
    window: RefCell<Window>,
}

#[derive(Default)]
struct Window {
    counts: Counts,
    histograms: LatencyHistograms,
    signals: Vec<(String, SignalValues<Instant>)>,
    ended: Option<Instant>,
    measured: Measured,
}

/// Everything since the end of the warmup.
#[derive(Default)]
struct Measured {
    counts: Counts,
    histograms: LatencyHistograms,
    header_counts: HeaderCounts,
    packets: PacketCounterDeltas,
}

impl Recorder {
    pub fn on_window(&self, metrics: &AggregateMetrics, measured: &AggregateMetrics) {
        let signals = metrics.response_signals().iter();
        *self.window.borrow_mut() = Window {
            counts: metrics.counts(),
            histograms: metrics.histograms().clone(),
            signals: signals.map(|(name, s)| (name.clone(), *s)).collect(),
            ended: metrics.window_end(),
            measured: Measured {
                counts: measured.counts(),
                histograms: measured.histograms().clone(),
                header_counts: measured.header_counts().clone(),
                packets: measured.packet_counters(),
            },
        };
    }

    pub fn on_progress(&self, update: &ProgressUpdate) {
        let window = self.window.take();
        let measured = window.measured;
        let mut report = self.published.0.lock().unwrap();
        report.seq += 1;
        report.elapsed_secs = update.elapsed.as_secs_f64();
        report.totals += window.counts;
        report.measured = measured.counts;
        report.header_counts = measured.header_counts;
        report.packets = measured.packets;
        report.histograms.merge(&window.histograms);
        // It only changes until the warmup has ended.
        let samples = |h: &LatencyHistograms| h.response_time.len();
        let in_warmup = samples(&report.histograms) - samples(&measured.histograms);
        if in_warmup != report.warmup.as_ref().map_or(0, samples) {
            report.warmup = report.histograms.since(&measured.histograms);
        }
        for (name, new) in window.signals {
            let age = window.ended.map(|end| end.duration_since(new.last_at));
            let mut signal = SignalReport {
                sum: new.sum,
                count: new.count,
                max: new.max,
                last: new.last,
                last_at: report.elapsed_secs - age.unwrap_or_default().as_secs_f64(),
            };
            if let Some(before) = report.signals.get(&name) {
                signal.sum += before.sum;
                signal.count += before.count;
            }
            report.signals.insert(name, signal);
        }
        report.target_rps = update.target_rps;
        report.backpressure_drops = update.backpressure_drops;
        report.first_errors = update.first_errors.clone();
        report.in_flight = update.saturation.in_flight_count;
        report.saturation = update.saturation.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_metrics::HdrMetricsCollector;
    use netanvil_types::{ExecutionResult, MetricsCollector, MetricsSummary, ResponseSignalConfig};
    use std::time::Duration;

    fn result(response_headers: Option<Vec<(String, String)>>) -> ExecutionResult {
        let now = Instant::now();
        ExecutionResult {
            request_id: 1,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            timing: Default::default(),
            status: Some(200),
            bytes_sent: 0,
            bytes_received: 0,
            response_size: 0,
            error: None,
            response_headers,
            response_body: None,
        }
    }

    /// A window during the warmup.
    fn tick(recorder: &Recorder, secs: u64, requests: u64) {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        (0..requests).for_each(|_| collector.record(&result(None)));
        let mut metrics = AggregateMetrics::new();
        metrics.merge(&collector.snapshot());
        tick_with(recorder, &metrics, &AggregateMetrics::new(), secs);
    }

    fn tick_with(
        recorder: &Recorder,
        metrics: &AggregateMetrics,
        measured: &AggregateMetrics,
        secs: u64,
    ) {
        recorder.on_window(metrics, measured);
        recorder.on_progress(&ProgressUpdate {
            elapsed: Duration::from_secs(secs),
            measured: Duration::from_secs(secs),
            remaining: Duration::ZERO,
            current_rps: 1.0,
            target_rps: 2.0,
            counts: Counts::default(),
            window: MetricsSummary::default(),
            latencies: Default::default(),
            first_errors: Default::default(),
            backpressure_drops: 0,
            saturation: Default::default(),
            packets: Default::default(),
            controller_state: Vec::new(),
        });
    }

    /// The leader's rate controller has to see the warmup, like a local one.
    #[test]
    fn windows_add_up_and_include_the_warmup() {
        let progress = Progress::default();
        let recorder = progress.recorder();
        assert!(progress.latest().is_none());
        tick(&recorder, 1, 10);
        tick(&recorder, 2, 5);
        let report = progress.latest().unwrap();
        assert_eq!((report.seq, report.elapsed_secs), (2, 2.0));
        assert_eq!(report.totals.requests, 15);
        assert_eq!(report.measured.requests, 0);
    }

    /// Sum and count add up; the maximum and the last value are those of the
    /// latest window that had any.
    #[test]
    fn response_signals_are_part_of_the_report() {
        let recorder = Progress::default().recorder();
        for (secs, loads) in [(1, vec!["9", "3"]), (2, vec!["4", "2"]), (3, vec![])] {
            let signal = ResponseSignalConfig {
                header: "X-Load".into(),
                signal_name: None,
                aggregation: Default::default(),
            };
            let collector =
                HdrMetricsCollector::with_signal_configs(0, vec![], false, vec![signal]);
            for load in loads {
                let headers = vec![("x-load".into(), load.into())];
                collector.record(&result(Some(headers)));
            }
            let mut metrics = AggregateMetrics::new();
            metrics.merge(&collector.snapshot());
            tick_with(&recorder, &metrics, &metrics, secs);
        }
        let report = recorder.published.latest().unwrap();
        let load = &report.signals["X-Load"];
        assert_eq!((load.sum, load.count), (18.0, 4));
        assert_eq!((load.max, load.last), (4.0, 2.0));
        // It was received in the second window.
        assert!(load.last_at > 1.0 && load.last_at <= 2.0, "{load:?}");
    }

    /// If the agent is lost, this is all the leader ever gets.
    #[test]
    fn packet_counts_are_those_since_the_warmup() {
        let recorder = Progress::default().recorder();
        let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
        snapshot.packets_sent = 10;
        snapshot.packets_lost = 3;
        snapshot.packets_given_up = 2;
        snapshot.packets_surplus = 1;
        let mut measured = AggregateMetrics::new();
        for secs in 1..=2 {
            measured.merge(&snapshot);
            let mut window = AggregateMetrics::new();
            window.merge(&snapshot);
            tick_with(&recorder, &window, &measured, secs);
        }
        let expected = PacketCounterDeltas {
            sent: 20,
            received: 0,
            lost: 6,
            given_up: 4,
            surplus: 2,
        };
        assert_eq!(recorder.published.latest().unwrap().packets, expected);
    }
}
