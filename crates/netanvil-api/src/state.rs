//! Live state shared between the coordinator and the HTTP handlers.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use netanvil_core::{ProgressUpdate, TestResult};
use netanvil_proto::{prometheus, LiveView, TestStatus};
use netanvil_types::target::TargetChanges;
use netanvil_types::{Protocol, SignalName, SignalStore, TestConfig, TooManySignals};

use crate::result::{end, live_view};

/// Shared state between the coordinator and HTTP server.
/// Written by the coordinator's on_progress callback, read by GET endpoints.
#[derive(Debug)]
pub struct SharedState {
    inner: Arc<Mutex<SharedStateInner>>,
}

#[derive(Debug, Clone, Default)]
struct SharedStateInner {
    pub status: TestStatus,
    pub metrics: Option<LiveView>,
    /// Signals pushed via PUT /signal. Read by the coordinator each tick.
    pub pushed_signals: SignalStore,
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
    /// How often somebody has asked it to stop, before its end or after.
    pub asked_to_stop: u64,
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

    /// Somebody asks the test to stop. Returns how often that was before.
    pub(crate) fn ask_to_stop(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        inner.is_ending = true;
        let before = inner.asked_to_stop;
        inner.asked_to_stop += 1;
        before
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
        inner.status = TestStatus {
            state: "running".into(),
            elapsed_secs: update.elapsed.as_secs_f64(),
            remaining_secs: update.remaining.as_secs_f64(),
            target_rps: update.target_rps,
            request_rate_rps: update.window.request_rate,
            total_requests: update.counts.requests,
            total_errors: update.counts.errors,
        };
        inner.metrics = Some(live_view(update));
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
            request_rate_rps: 0.0,
            total_requests: result.counts.requests,
            total_errors: result.counts.errors,
            ..inner.status.clone()
        };
        if let Some(metrics) = &mut inner.metrics {
            end(metrics, result);
        }
    }

    pub fn get_status(&self) -> TestStatus {
        let inner = self.inner.lock().unwrap();
        let mut status = inner.status.clone();
        if inner.is_ending && status.state != "completed" {
            status.state = "draining".into();
        }
        status
    }

    pub fn get_metrics(&self) -> Option<LiveView> {
        self.inner.lock().unwrap().metrics.clone()
    }

    /// The same for Prometheus.
    pub fn prometheus(&self) -> String {
        let inner = self.inner.lock().unwrap();
        prometheus::write(inner.metrics.as_ref(), inner.node_id.as_deref())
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
    pub fn push_signal(&self, name: SignalName, value: f64) -> Result<(), TooManySignals> {
        let mut inner = self.inner.lock().unwrap();
        inner.pushed_signals.push(name, value, Instant::now())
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
    use netanvil_metrics::histogram::new_latency_histogram;
    use netanvil_metrics::LatencyBuckets;
    use netanvil_types::{ControllerMetric, Counts, MetricsSummary, SaturationInfo};
    use std::time::Duration;

    fn progress() -> ProgressUpdate {
        let mut latencies = new_latency_histogram();
        latencies.record_n(4_000_000, 100).unwrap();
        latencies.record_n(8_000_000, 9388).unwrap();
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
                request_rate: 940.0,
                throughput_recv_bps: Some(2e6),
                latency_p50_ns: Some(5_000_000),
                latency_p90_ns: Some(10_000_000),
                latency_p99_ns: Some(20_000_000),
                service_time_p99_ns: Some(15_000_000),
                ..Default::default()
            },
            latencies: LatencyBuckets::of(&latencies),
            first_errors: Default::default(),
            backpressure_drops: 70,
            saturation: SaturationInfo {
                connection_wait_mean_ns: 1_500_000,
                workers_behind: Some(2),
                in_flight_count: 6,
                in_flight_capacity: 8,
                ..Default::default()
            },
            packets: Default::default(),
            controller_state: vec![ControllerMetric {
                name: "netanvil_arbiter_in_cooldown",
                help: "",
                value: 1.0,
            }],
        }
    }

    #[track_caller]
    fn exports(state: &SharedState, lines: &[&str]) {
        let body = state.prometheus();
        for line in lines {
            assert!(body.lines().any(|l| l == *line), "{line} is not in {body}");
        }
    }

    /// Histogram: only requests with a latency. Counters: the whole test, not the
    /// latest window.
    #[test]
    fn totals_and_the_latest_window_are_kept_apart() {
        let state = SharedState::new();
        state.update_from_progress(&progress());
        let view = state.get_metrics().unwrap();
        assert_eq!(view.totals.backpressure_drops, Some(70));
        assert_eq!(view.totals.abandoned_requests, None, "not known yet");
        let window = view.window.unwrap();
        assert_eq!((window.in_flight, window.in_flight_limit), (6, Some(8)));
        assert_eq!(window.throughput_recv_mbps, Some(16.0));
        assert_eq!(state.get_status().request_rate_rps, window.request_rate_rps);
        exports(
            &state,
            &[
                "netanvil_latency_seconds_bucket{le=\"0.005\"} 100",
                "netanvil_latency_seconds_count 9488",
                "netanvil_backpressure_drops_total 70",
                "netanvil_workers_behind 2",
                "netanvil_arbiter_in_cooldown 1",
                "netanvil_requests_per_second 940",
                "netanvil_connection_wait_mean_seconds 0.0015",
            ],
        );
        // In the unit of its name.
        let body = state.prometheus();
        let mut lines = body.lines();
        let sum = lines.find_map(|l| l.strip_prefix("netanvil_latency_seconds_sum "));
        let sum: f64 = sum.unwrap().parse().unwrap();
        let expected = 100.0 * 0.004 + 9388.0 * 0.008;
        assert!(
            (sum / expected - 1.0).abs() < 0.001,
            "{sum}, not {expected}"
        );
    }

    /// Drops go on after the last tick.
    #[test]
    fn the_final_counters_are_those_of_the_result() {
        let state = SharedState::new();
        state.update_from_progress(&progress());
        let mut result = TestResult {
            abandoned_requests: 3,
            ..Default::default()
        };
        result.counts.requests = 9600;
        result.counts.bytes_sent = 5;
        result.saturation.backpressure_drops = 75;
        state.complete(&result);
        exports(
            &state,
            &[
                "netanvil_requests_total 9600",
                "netanvil_sent_bytes_total 5",
                "netanvil_backpressure_drops_total 75",
                "netanvil_abandoned_requests_total 3",
                "netanvil_latency_seconds_count 0",
                "netanvil_requests_per_second 0",
                "netanvil_target_requests_per_second 0",
                "netanvil_test_running 0",
            ],
        );
        assert_eq!(state.get_metrics().unwrap().window, None);
        let status = state.get_status();
        assert_eq!(
            (status.state.as_str(), status.total_requests),
            ("completed", 9600)
        );
        assert_eq!((status.request_rate_rps, status.target_rps), (0.0, 0.0));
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
        assert_eq!(metrics.get("error_ratio"), Some(&serde_json::Value::Null));
        for name in ["latency_p99_ms", "service_time_p50_ms"] {
            assert_eq!(metrics["window"].get(name), Some(&serde_json::Value::Null));
        }
        let body = state.prometheus();
        for name in ["error_ratio", "window_latency_seconds"] {
            assert!(!body.contains(&format!("netanvil_{name}")), "{body}");
        }
    }

    #[test]
    fn nothing_is_left_of_a_test_after_a_reset() {
        let state = SharedState::new();
        state.set_node_id("a".into());
        state.update_from_progress(&progress());
        exports(&state, &["netanvil_test_running{node_id=\"a\"} 1"]);
        state.reset_metrics();
        assert!(state.get_metrics().is_none());
        exports(&state, &["netanvil_test_running{node_id=\"a\"} 0"]);
        assert!(!state.prometheus().contains("requests_total"));
        let status = state.get_status();
        assert_eq!((status.state.as_str(), status.total_requests), ("", 0));
    }

    #[test]
    fn pushed_signal_stays_until_the_test_ends_or_it_expires() {
        let state = SharedState::new();
        let name = "load".to_string().try_into().unwrap();
        state.push_signal(name, 80.0).unwrap();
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
