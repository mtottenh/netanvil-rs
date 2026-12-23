//! Live state shared between the coordinator and the HTTP handlers.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use netanvil_core::ProgressUpdate;
use netanvil_proto::{MetricsView, TestStatus};
use netanvil_types::Protocol;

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

    /// Set the protocol of the test that is about to run.
    pub fn set_protocol(&self, protocol: Protocol) {
        self.inner.lock().unwrap().protocol = Some(protocol);
    }

    /// The protocol of the running test. HTTP unless set.
    pub fn protocol(&self) -> Protocol {
        self.inner
            .lock()
            .unwrap()
            .protocol
            .unwrap_or(Protocol::Http)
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
        let secs = update.elapsed.as_secs_f64().max(0.001);
        let ms = |ns: Option<u64>| ns.map(|ns| ns as f64 / 1e6);
        inner.metrics = Some(MetricsView {
            current_rps: update.current_rps,
            target_rps: update.target_rps,
            total_requests: counts.requests,
            total_errors: counts.errors,
            error_rate: counts.error_rate(),
            latency_p50_ms: ms(window.latency_p50_ns),
            latency_p90_ms: ms(window.latency_p90_ns),
            latency_p99_ms: ms(window.latency_p99_ns),
            service_time_p50_ms: ms(window.service_time_p50_ns),
            service_time_p90_ms: ms(window.service_time_p90_ns),
            service_time_p99_ms: ms(window.service_time_p99_ns),
            elapsed_secs: update.elapsed.as_secs_f64(),
            remaining_secs: update.remaining.as_secs_f64(),
            bytes_sent: counts.bytes_sent,
            bytes_received: counts.bytes_received,
            throughput_send_mbps: counts.bytes_sent as f64 * 8.0 / secs / 1e6,
            throughput_recv_mbps: counts.bytes_received as f64 * 8.0 / secs / 1e6,
            latency_buckets: update.latency_buckets.clone(),
            latency_sum_ns: update.latency_sum_ns,
            saturation: update.saturation.clone(),
            packets_sent: update.packets.sent,
            packets_received: update.packets.received,
            packets_lost: update.packets.lost,
            packets_given_up: update.packets.given_up,
            timeout_count: counts.timeouts,
            rejected: counts.rejected,
            not_connected: counts.not_connected,
            broken: counts.broken(),
            client_errors: counts.client_errors,
            generator_errors: counts.generator_errors,
        });
    }

    pub fn get_status(&self) -> TestStatus {
        self.inner.lock().unwrap().status.clone()
    }

    pub fn get_metrics(&self) -> Option<MetricsView> {
        self.inner.lock().unwrap().metrics.clone()
    }

    pub fn mark_completed(&self) {
        self.inner.lock().unwrap().status.state = "completed".into();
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
            saturation: SaturationInfo::default(),
            packets: Default::default(),
        }
    }

    /// All in the unit of its name, and only about requests with a latency.
    #[test]
    fn the_latency_histogram_is_consistent() {
        let state = SharedState::new();
        state.update_from_progress(&progress());
        let body = crate::handlers::build_prometheus_body(&state);
        for line in [
            "netanvil_latency_nanoseconds_bucket{le=\"5000000\"} 100",
            "netanvil_latency_nanoseconds_bucket{le=\"+Inf\"} 9488",
            "netanvil_latency_nanoseconds_count 9488",
            "netanvil_latency_nanoseconds_sum 95000000000",
        ] {
            assert!(body.lines().any(|l| l == line), "{line} is not in {body}");
        }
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
        let body = crate::handlers::build_prometheus_body(&state);
        assert!(!body.contains("\nnetanvil_service_time_p99_seconds"));
        assert!(!body.contains("\nnetanvil_error_rate"));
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
        let prometheus = crate::handlers::build_prometheus_body(&state);
        assert!(prometheus.contains("\nnetanvil_service_time_p99_seconds 0.015"));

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
