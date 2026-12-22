//! Running totals of a test, for reports to its leader.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use netanvil_core::{AggregateMetrics, LatencyHistograms, ProgressUpdate};
use netanvil_proto::cluster::{Counts, WindowReport};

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
    histograms: LatencyHistograms,
    /// Values, count, maximum and last value of each signal.
    signals: Vec<(String, f64, u64, f64, f64)>,
}

impl Recorder {
    pub fn on_window(&self, metrics: &AggregateMetrics) {
        let mut window = self.window.borrow_mut();
        window.histograms = LatencyHistograms::default();
        window.histograms.add_window(metrics);
        window.signals = metrics
            .response_signals()
            .iter()
            .filter(|(_, s)| s.count > 0)
            .map(|(name, s)| (name.clone(), s.sum, s.count, s.max, s.last))
            .collect();
    }

    pub fn on_progress(&self, update: &ProgressUpdate) {
        let window = self.window.take();
        let mut report = self.published.0.lock().unwrap();
        report.seq += 1;
        report.elapsed_secs = update.elapsed.as_secs_f64();
        let seen = &update.window;
        report.totals += Counts {
            requests: seen.total_requests,
            errors: seen.total_errors,
            timeouts: seen.timeout_count,
            generator_errors: seen.generator_errors,
            in_flight_drops: seen.in_flight_drops,
            bytes_sent: seen.bytes_sent,
            bytes_received: seen.bytes_received,
        };
        report.measured = Counts {
            requests: update.total_requests,
            errors: update.total_errors,
            timeouts: update.total_timeouts,
            generator_errors: update.total_generator_errors,
            // The engine only knows these per window or at the end.
            in_flight_drops: report.totals.in_flight_drops,
            bytes_sent: update.total_bytes_sent,
            bytes_received: update.total_bytes_received,
        };
        report.histograms.merge(&window.histograms);
        for (name, sum, count, max, last) in window.signals {
            let signal = report.signals.entry(name).or_default();
            signal.sum += sum;
            signal.count += count;
            signal.max = max;
            signal.last = last;
        }
        report.target_rps = update.target_rps;
        report.current_rps = update.current_rps;
        report.in_flight = update.saturation.in_flight_count;
        report.saturation = update.saturation.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::MetricsSummary;
    use std::time::Duration;

    fn tick(recorder: &Recorder, secs: u64, requests: u64) {
        recorder.on_window(&AggregateMetrics::new());
        recorder.on_progress(&ProgressUpdate {
            elapsed: Duration::from_secs(secs),
            remaining: Duration::ZERO,
            current_rps: 1.0,
            target_rps: 2.0,
            total_requests: 0,
            total_errors: 0,
            window: MetricsSummary {
                total_requests: requests,
                ..Default::default()
            },
            latency_buckets: Vec::new(),
            saturation: Default::default(),
            total_bytes_sent: 0,
            total_bytes_received: 0,
            packets_sent: 0,
            packets_received: 0,
            packets_lost: 0,
            total_timeouts: 0,
            total_generator_errors: 0,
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
}
