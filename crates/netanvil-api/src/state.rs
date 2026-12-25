//! Live state shared between the coordinator and the HTTP handlers.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use netanvil_core::{progress, ProgressUpdate, TestResult};
use netanvil_proto::{MetricsView, TestStatus};
use netanvil_types::target::TargetChanges;
use netanvil_types::{Protocol, TestConfig};

/// Shared state between the coordinator and HTTP server.
/// Written by the coordinator's on_progress callback, read by GET endpoints.
#[derive(Debug)]
pub struct SharedState {
    inner: Arc<Mutex<SharedStateInner>>,
}

#[derive(Debug, Clone, Default)]
struct SharedStateInner {
    pub status: TestStatus,
    pub metrics: Option<MetricsView>,
    /// Signals pushed via PUT /signal. Read by the coordinator each tick.
    pub pushed_signals: netanvil_types::SignalStore,
    /// Node identifier, included as a label in Prometheus metrics.
    pub node_id: Option<String>,
    /// Protocol of the running test, which decides what a target looks like.
    pub protocol: Option<Protocol>,
    /// How long the body of each of its requests is, if that is fixed.
    pub body_length: Option<usize>,
    /// Whether it takes new targets. Missing until its generators are known.
    pub target_changes: Option<TargetChanges>,
    /// It sends no more requests, or has been told to stop.
    pub is_ending: bool,
    /// Somebody has asked it to stop, before its end or after.
    pub was_asked_to_stop: bool,
}

impl Default for SharedState {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SharedStateInner::default())),
        }
    }

    /// Set the node identifier for Prometheus metric labels.
    pub fn set_node_id(&self, id: String) {
        self.inner.lock().unwrap().node_id = Some(id);
    }

    /// Set what changes to the test that is about to run are checked against.
    pub fn set_test(&self, config: &TestConfig) {
        let mut inner = self.inner.lock().unwrap();
        inner.protocol = Some(config.protocol_kind());
        inner.body_length = config.body_length();
        inner.target_changes = None;
    }

    /// Set whether the test takes new targets, as soon as it is prepared.
    pub fn set_target_changes(&self, changes: TargetChanges) {
        self.inner.lock().unwrap().target_changes = Some(changes);
    }

    /// `None` until it is set.
    pub fn target_changes(&self) -> Option<TargetChanges> {
        self.inner.lock().unwrap().target_changes.clone()
    }

    /// The length of the body of each request of the running test, or `None` if
    /// that is not fixed or not known.
    pub fn body_length(&self) -> Option<usize> {
        self.inner.lock().unwrap().body_length
    }

    /// The protocol of the running test. `None` until it is set.
    pub fn protocol(&self) -> Option<Protocol> {
        self.inner.lock().unwrap().protocol
    }

    /// The test sends no more requests.
    pub(crate) fn set_ending(&self) {
        self.inner.lock().unwrap().is_ending = true;
    }

    /// Somebody asks the test to stop. Returns whether that is the first time.
    pub(crate) fn ask_to_stop(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.is_ending = true;
        !std::mem::replace(&mut inner.was_asked_to_stop, true)
    }

    pub fn is_ending(&self) -> bool {
        self.inner.lock().unwrap().is_ending
    }

    /// Get the node identifier (if set).
    pub fn get_node_id(&self) -> Option<String> {
        self.inner.lock().unwrap().node_id.clone()
    }

    /// Update from a ProgressUpdate (called by the coordinator callback).
    pub fn update_from_progress(&self, update: &ProgressUpdate) {
        let mut inner = self.inner.lock().unwrap();
        let (counts, window) = (&update.counts, &update.window);
        inner.status = TestStatus {
            state: "running".into(),
            elapsed_secs: update.elapsed.as_secs_f64(),
            remaining_secs: update.remaining.as_secs_f64(),
            target_rps: update.target_rps,
            current_rps: update.current_rps,
            total_requests: counts.requests,
            total_errors: counts.errors,
        };
        let (throughput_send_mbps, throughput_recv_mbps) = update.throughput_mbps();
        let ms = |ns: Option<u64>| ns.map(|ns| ns as f64 / 1e6);
        let mut metrics = MetricsView {
            current_rps: update.current_rps,
            target_rps: update.target_rps,
            latency_p50_ms: ms(window.latency_p50_ns),
            latency_p90_ms: ms(window.latency_p90_ns),
            latency_p99_ms: ms(window.latency_p99_ns),
            service_time_p50_ms: ms(window.service_time_p50_ns),
            service_time_p90_ms: ms(window.service_time_p90_ns),
            service_time_p99_ms: ms(window.service_time_p99_ns),
            elapsed_secs: update.elapsed.as_secs_f64(),
            remaining_secs: update.remaining.as_secs_f64(),
            throughput_send_mbps,
            throughput_recv_mbps,
            saturation: update.saturation.clone(),
            ..Default::default()
        };
        metrics.set_counts(counts);
        metrics.set_packets(&update.packets);
        metrics.latency_buckets = update.latency_buckets.clone();
        metrics.latency_sum_ns = update.latency_sum_ns;
        metrics.backpressure_drops = update.backpressure_drops;
        inner.metrics = Some(metrics);
    }

    /// The test has ended. Its counters now include what happened after the last
    /// tick, so that they agree with the result. Nothing has a rate or a latency
    /// any more.
    pub fn complete(&self, result: &TestResult) {
        let mut inner = self.inner.lock().unwrap();
        inner.status = TestStatus {
            state: "completed".into(),
            remaining_secs: 0.0,
            target_rps: 0.0,
            current_rps: 0.0,
            total_requests: result.total_requests,
            total_errors: result.total_errors,
            ..inner.status.clone()
        };
        let Some(metrics) = &mut inner.metrics else {
            return;
        };
        *metrics = MetricsView {
            current_rps: 0.0,
            target_rps: 0.0,
            remaining_secs: 0.0,
            latency_p50_ms: None,
            latency_p90_ms: None,
            latency_p99_ms: None,
            service_time_p50_ms: None,
            service_time_p90_ms: None,
            service_time_p99_ms: None,
            throughput_send_mbps: result.throughput_send_mbps,
            throughput_recv_mbps: result.throughput_recv_mbps,
            ..std::mem::take(metrics)
        };
        metrics.set_counts(&result.counts);
        metrics.set_packets(&result.packets());
        let latencies = &result.histograms.response_time;
        metrics.latency_buckets = progress::latency_buckets(latencies);
        metrics.latency_sum_ns = progress::latency_sum_ns(latencies);
        metrics.backpressure_drops = result.saturation.backpressure_drops;
    }

    pub fn get_status(&self) -> TestStatus {
        let inner = self.inner.lock().unwrap();
        let mut status = inner.status.clone();
        if inner.is_ending && status.state != "completed" {
            status.state = "draining".into();
        }
        status
    }

    pub fn get_metrics(&self) -> Option<MetricsView> {
        self.inner.lock().unwrap().metrics.clone()
    }

    /// Reset metrics to zero/empty. Called when a test ends so that
    /// Prometheus gauges don't retain stale values from the last run.
    pub fn reset_metrics(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.metrics = None;
        inner.pushed_signals.clear();
        inner.status = TestStatus::default();
    }

    /// Push an external signal (e.g., from PUT /signal).
    /// Overwrites any existing signal with the same name.
    pub fn push_signal(&self, name: String, value: f64) {
        let mut inner = self.inner.lock().unwrap();
        inner.pushed_signals.push(name, value, Instant::now());
    }

    /// The pushed signals that are still current. A value lasts for
    /// [`netanvil_types::SIGNAL_LIFETIME`] unless it is replaced earlier.
    pub fn pushed_signals(&self) -> Vec<(String, f64)> {
        let mut inner = self.inner.lock().unwrap();
        inner.pushed_signals.current(Instant::now())
    }
}

impl Clone for SharedState {
    fn clone(&self) -> Self {
        // SharedState's inner Arc handles the real sharing;
        // this clone just bumps the Arc refcount.
        Self {
            inner: self.inner.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_core::ProgressUpdate;
    use netanvil_types::{Counts, MetricsSummary, SaturationInfo};
    use std::time::Duration;

    fn progress() -> ProgressUpdate {
        ProgressUpdate {
            elapsed: Duration::from_secs(10),
            measured: Duration::from_secs(8),
            remaining: Duration::from_secs(50),
            target_rps: 1000.0,
            current_rps: 950.0,
            counts: Counts {
                requests: 9500,
                errors: 12,
                bytes_sent: 1_000_000,
                bytes_received: 2_000_000,
                ..Default::default()
            },
            window: MetricsSummary {
                latency_p50_ns: Some(5_000_000),
                latency_p90_ns: Some(10_000_000),
                latency_p99_ns: Some(20_000_000),
                service_time_p99_ns: Some(15_000_000),
                ..Default::default()
            },
            latency_buckets: vec![(5e6, 100), (1e7, 500), (f64::INFINITY, 9488)],
            latency_sum_ns: 9.5e10,
            backpressure_drops: 70,
            saturation: SaturationInfo {
                connection_wait_mean_ns: 1_500_000,
                workers_behind: Some(2),
                ..Default::default()
            },
            packets: Default::default(),
        }
    }

    /// Histogram: in the unit of its name, only requests with a latency.
    /// Counters: the whole test, not the latest window.
    #[test]
    fn histograms_and_counters_are_consistent() {
        let state = SharedState::new();
        state.update_from_progress(&progress());
        let body = crate::prometheus::exposition(&state);
        for line in [
            "netanvil_latency_nanoseconds_bucket{le=\"5000000\"} 100",
            "netanvil_latency_nanoseconds_bucket{le=\"+Inf\"} 9488",
            "netanvil_latency_nanoseconds_count 9488",
            "netanvil_latency_nanoseconds_sum 95000000000",
            "netanvil_backpressure_drops_total 70",
            "netanvil_workers_behind 2",
        ] {
            assert!(body.lines().any(|l| l == line), "{line} is not in {body}");
        }
    }

    #[test]
    fn waits_for_connections_are_no_saturation_of_the_client() {
        use netanvil_types::{ClientSignal, SaturationAssessment};
        for (assessment, signal, saturated, too_few) in [
            (
                SaturationAssessment::WaitedForConnections,
                ClientSignal::TooFewConnections,
                0,
                1,
            ),
            (
                SaturationAssessment::BothSaturated,
                ClientSignal::LateStarts,
                1,
                0,
            ),
        ] {
            let mut progress = progress();
            progress.saturation.assessment = assessment;
            progress.saturation.client_signals = vec![signal];
            let state = SharedState::new();
            state.update_from_progress(&progress);
            let body = crate::prometheus::exposition(&state);
            for line in [
                format!("netanvil_client_saturated {saturated}"),
                format!("netanvil_too_few_connections {too_few}"),
            ] {
                assert!(body.lines().any(|l| l == line), "{line} is not in {body}");
            }
        }
    }

    /// Like the bytes, and what the result says.
    #[test]
    fn throughput_does_not_depend_on_the_warmup() {
        let state = SharedState::new();
        let throughput = || {
            let metrics = state.get_metrics().unwrap();
            (metrics.throughput_send_mbps, metrics.throughput_recv_mbps)
        };
        state.update_from_progress(&progress());
        assert_eq!(throughput(), (1.0, 2.0));
        state.complete(&TestResult {
            throughput_send_mbps: 3.0,
            throughput_recv_mbps: 4.0,
            ..Default::default()
        });
        assert_eq!(throughput(), (3.0, 4.0));
    }

    /// Drops go on after the last tick.
    #[test]
    fn the_final_counters_are_those_of_the_result() {
        let state = SharedState::new();
        state.update_from_progress(&progress());
        let mut result = TestResult {
            total_requests: 9600,
            packets_sent: 9700,
            ..Default::default()
        };
        result.counts.requests = 9600;
        result.saturation.backpressure_drops = 75;
        state.complete(&result);
        let body = crate::prometheus::exposition(&state);
        for line in [
            "netanvil_requests_total 9600",
            "netanvil_backpressure_drops_total 75",
        ] {
            assert!(body.lines().any(|l| l == line), "{line} is not in {body}");
        }
        assert_eq!(state.get_status().state, "completed");
    }

    #[test]
    fn what_was_not_measured_is_missing() {
        let state = SharedState::new();
        state.update_from_progress(&ProgressUpdate {
            counts: Counts::default(),
            window: MetricsSummary::default(),
            ..progress()
        });
        let metrics = serde_json::to_value(state.get_metrics().unwrap()).unwrap();
        for name in ["error_rate", "latency_p99_ms", "service_time_p50_ms"] {
            assert!(metrics[name].is_null(), "{name}: {}", metrics[name]);
        }
        let body = crate::prometheus::exposition(&state);
        assert!(!body.contains("\nnetanvil_service_time_p99_seconds"));
        assert!(!body.contains("\nnetanvil_error_rate"));
    }

    #[test]
    fn a_completed_test_has_no_rate() {
        let state = SharedState::new();
        state.update_from_progress(&progress());
        state.complete(&TestResult {
            total_requests: 9600,
            ..Default::default()
        });
        let status = state.get_status();
        assert_eq!((status.current_rps, status.target_rps), (0.0, 0.0));
        assert_eq!(status.total_requests, 9600);
        let body = crate::prometheus::exposition(&state);
        for line in ["netanvil_request_rate 0.0", "netanvil_target_rps 0.0"] {
            assert!(body.lines().any(|l| l == line), "{line} is not in {body}");
        }
        assert!(
            !body.contains("\nnetanvil_service_time_p99_seconds"),
            "{body}"
        );
    }

    #[test]
    fn reset_metrics_zeroes_state_after_test() {
        let state = SharedState::new();

        // Simulate a running test with non-zero metrics.
        state.update_from_progress(&progress());

        // Verify metrics are populated.
        let m = state.get_metrics().expect("metrics should be present");
        assert!(m.total_requests > 0);
        assert!(m.current_rps > 0.0);
        assert_eq!(m.service_time_p99_ms, Some(15.0));
        let prometheus = crate::prometheus::exposition(&state);
        assert!(prometheus.contains("\nnetanvil_service_time_p99_seconds 0.015"));
        assert!(prometheus.contains("\nnetanvil_connection_wait_mean_nanoseconds 1500000\n"));

        // Reset (simulates test completion).
        state.reset_metrics();

        // Metrics should now be None (Prometheus handler returns empty).
        assert!(state.get_metrics().is_none(), "metrics should be cleared");

        // Status should be back to defaults.
        let status = state.get_status();
        assert_eq!(status.state, "");
        assert_eq!(status.total_requests, 0);
        assert_eq!(status.current_rps, 0.0);
    }

    #[test]
    fn pushed_signal_stays_until_the_test_ends_or_it_expires() {
        let state = SharedState::new();
        state.push_signal("load".into(), 80.0);
        // The controller runs more often than the source pushes.
        for _ in 0..3 {
            assert_eq!(state.pushed_signals(), vec![("load".to_string(), 80.0)]);
        }
        state.reset_metrics();
        assert!(
            state.pushed_signals().is_empty(),
            "must not leak into the next test"
        );
    }
}
