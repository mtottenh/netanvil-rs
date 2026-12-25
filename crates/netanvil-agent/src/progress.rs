//! Running totals of a test, for reports to its leader.

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_core::{AggregateMetrics, LatencyHistograms, ProgressUpdate, WorkersUpdate};
use netanvil_proto::cluster::{Counts, Load, SignalReport, WindowReport};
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
            due: Cell::default(),
        }
    }
}

/// Puts together what the engine tells about a window in several callbacks, so that
/// a report never shows half a window.
pub(crate) struct Recorder {
    published: Progress,
    window: RefCell<Window>,
    /// Requests that were due until the end of the latest window.
    due: Cell<f64>,
}

#[derive(Default)]
struct Window {
    counts: Counts,
    histograms: LatencyHistograms,
    signals: Vec<(String, SignalValues<Instant>)>,
    /// When the last worker has reported.
    ended: Option<Instant>,
    measured: Measured,
    length: Duration,
    /// What is added to those of the windows before.
    load: Load,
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
            load: Load {
                delayed: metrics.total_delay_count_over_1ms(),
                timer_delay_ns: metrics.timer_delay_sum_ns(),
                worker_delay_ns: metrics.worker_delay_sum_ns(),
                task_delay_ns: metrics.task_delay_sum_ns(),
                longest_delays_ns: vec![metrics.total_delay_max_ns()],
                ..Default::default()
            },
            length: Duration::ZERO,
        };
    }

    /// Called after `on_window`. Each worker may have so many connections on this machine.
    pub fn on_workers(&self, update: &WorkersUpdate, connections: Option<u64>) {
        let window = &mut *self.window.borrow_mut();
        window.length = update.length;
        window.load.due = update.due;
        window.load.dropped = update.dropped;
        window.load.connections = connections;
    }

    pub fn on_progress(&self, update: &ProgressUpdate) {
        let window = self.window.take();
        let behind = window.behind();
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
        report.current_rps = update.current_rps;
        report.in_flight = update.saturation.in_flight_count;
        report.saturation = update.saturation.clone();
        self.due.set(self.due.get() + window.load.due);
        let part = behind.as_secs_f64() / window.length.as_secs_f64().max(1e-3);
        let due = self.due.get() - window.load.due * part;
        let load = report.load.get_or_insert_default();
        add_load(load, window.load);
        load.due = due;
        load.secs = update.elapsed.saturating_sub(behind).as_secs_f64();
        load.dropped_measured = update.backpressure_drops;
    }
}

impl Window {
    /// How long before its end the workers have reported. If none of them has, what they
    /// have not done is about all of it.
    fn behind(&self) -> Duration {
        let since = |ended: Instant| ended.elapsed().min(self.length);
        self.ended.map_or(Duration::ZERO, since)
    }
}

/// Add what happened in another window.
fn add_load(sum: &mut Load, window: Load) {
    sum.connections = window.connections;
    sum.dropped += window.dropped;
    sum.delayed += window.delayed;
    for (sum, new) in [
        (&mut sum.timer_delay_ns, window.timer_delay_ns),
        (&mut sum.worker_delay_ns, window.worker_delay_ns),
        (&mut sum.task_delay_ns, window.task_delay_ns),
    ] {
        *sum = sum.saturating_add(new);
    }
    let longest = &mut sum.longest_delays_ns;
    longest.splice(..0, window.longest_delays_ns);
    longest.truncate(LATEST);
}

/// So many windows can pass until the leader gets the next report, if it has to ask
/// again.
const LATEST: usize = 8;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use netanvil_core::WorkerWindow;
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
        recorder.on_progress(&update(secs));
    }

    pub fn update(secs: u64) -> ProgressUpdate {
        ProgressUpdate {
            elapsed: Duration::from_secs(secs),
            measured: Duration::from_secs(secs),
            remaining: Duration::ZERO,
            current_rps: 1.0,
            target_rps: 2.0,
            counts: Counts::default(),
            window: MetricsSummary::default(),
            latency_buckets: Vec::new(),
            latency_sum_ns: 0.0,
            backpressure_drops: 0,
            saturation: Default::default(),
            packets: Default::default(),
        }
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

    /// The leader takes the difference between any two reports.
    #[test]
    fn the_load_is_about_the_time_that_the_workers_tell_of() {
        let progress = Progress::default();
        let recorder = progress.recorder();
        // What a worker has not reported yet is not missing. `None`: it does not answer.
        let window = |secs, behind: Option<u64>, late: u64| {
            let mut snapshot = HdrMetricsCollector::new(0, vec![], false).snapshot();
            snapshot.counts.requests = 100;
            snapshot.total_delay_count_over_1ms = late;
            snapshot.worker_delay_sum_ns = late * 2_000_000;
            snapshot.total_delay_max_ns = late * 1_000_000;
            let mut metrics = AggregateMetrics::new();
            if let Some(behind) = behind {
                snapshot.window_end = Instant::now() - Duration::from_millis(behind);
                metrics.merge(&snapshot);
            }
            recorder.on_window(&metrics, &AggregateMetrics::new());
            let workers = WorkersUpdate {
                is_first: secs == 1,
                length: Duration::from_secs(1),
                due: 100.0,
                handed_out: 100 - late,
                dropped: late,
                workers: &[] as &[WorkerWindow],
                silent: &[],
            };
            recorder.on_workers(&workers, Some(80));
            recorder.on_progress(&update(secs));
            progress.latest().unwrap().load.unwrap()
        };
        // It may take a moment until the time is taken.
        let is_within = |load: &Load, times: std::ops::RangeInclusive<f64>| {
            assert!(times.contains(&load.secs), "{load:?}");
            assert!((load.due - 100.0 * load.secs).abs() < 1e-6, "{load:?}");
        };
        is_within(&window(1, Some(300), 0), 0.0..=0.7);
        let second = window(2, Some(0), 3);
        is_within(&second, 1.0..=2.0);
        assert_eq!((second.dropped, second.delayed), (3, 3));
        is_within(&window(3, None, 0), 3.0..=3.0);
        // Longer ago than the window began.
        let load = window(4, Some(5_000), 1);
        is_within(&load, 3.0..=3.0);
        assert_eq!(load.worker_delay_ns, 8_000_000);
        assert_eq!(load.longest_delays_ns, [1_000_000, 0, 3_000_000, 0]);
        assert_eq!(load.connections, Some(80));
        (5..20).for_each(|secs| drop(window(secs, Some(0), secs)));
        let longest = window(20, Some(0), 20).longest_delays_ns;
        assert_eq!((longest.len(), longest[0]), (LATEST, 20_000_000));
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
