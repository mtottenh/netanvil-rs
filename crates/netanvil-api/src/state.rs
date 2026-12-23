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
        inner.status = TestStatus {
            state: "running".into(),
            elapsed_secs: update.elapsed.as_secs_f64(),
            remaining_secs: update.remaining.as_secs_f64(),
            target_rps: update.target_rps,
            current_rps: update.current_rps,
            total_requests: update.total_requests,
            total_errors: update.total_errors,
        };
        let secs = update.elapsed.as_secs_f64().max(0.001);
        inner.metrics = Some(MetricsView {
            current_rps: update.current_rps,
            target_rps: update.target_rps,
            total_requests: update.total_requests,
            total_errors: update.total_errors,
            error_rate: if update.total_requests > 0 {
                update.total_errors as f64 / update.total_requests as f64
            } else {
                0.0
            },
            latency_p50_ms: update.window.latency_p50_ns.unwrap_or(0) as f64 / 1_000_000.0,
            latency_p90_ms: update.window.latency_p90_ns.unwrap_or(0) as f64 / 1_000_000.0,
            latency_p99_ms: update.window.latency_p99_ns.unwrap_or(0) as f64 / 1_000_000.0,
            service_time_p50_ms: update.window.service_time_p50_ns.unwrap_or(0) as f64 / 1e6,
            service_time_p90_ms: update.window.service_time_p90_ns.unwrap_or(0) as f64 / 1e6,
            service_time_p99_ms: update.window.service_time_p99_ns.unwrap_or(0) as f64 / 1e6,
            elapsed_secs: update.elapsed.as_secs_f64(),
            remaining_secs: update.remaining.as_secs_f64(),
            bytes_sent: update.total_bytes_sent,
            bytes_received: update.total_bytes_received,
            throughput_send_mbps: update.total_bytes_sent as f64 * 8.0 / secs / 1_000_000.0,
            throughput_recv_mbps: update.total_bytes_received as f64 * 8.0 / secs / 1_000_000.0,
            latency_buckets: update.latency_buckets.clone(),
            saturation: update.saturation.clone(),
            packets_sent: update.packets.sent,
            packets_received: update.packets.received,
            packets_lost: update.packets.lost,
            packets_given_up: update.packets.given_up,
            timeout_count: update.total_timeouts,
            generator_errors: update.total_generator_errors,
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
    use netanvil_types::{MetricsSummary, SaturationInfo};
    use std::time::Duration;

    #[test]
    fn reset_metrics_zeroes_state_after_test() {
        let state = SharedState::new();

        // Simulate a running test with non-zero metrics.
        state.update_from_progress(&ProgressUpdate {
            elapsed: Duration::from_secs(10),
            remaining: Duration::from_secs(50),
            target_rps: 1000.0,
            current_rps: 950.0,
            total_requests: 9500,
            total_errors: 12,
            total_bytes_sent: 1_000_000,
            total_bytes_received: 2_000_000,
            window: MetricsSummary {
                latency_p50_ns: Some(5_000_000),
                latency_p90_ns: Some(10_000_000),
                latency_p99_ns: Some(20_000_000),
                service_time_p99_ns: Some(15_000_000),
                ..Default::default()
            },
            latency_buckets: vec![(0.005, 100), (0.01, 500), (f64::INFINITY, 9500)],
            saturation: SaturationInfo::default(),
            packets: Default::default(),
            total_timeouts: 0,
            total_generator_errors: 0,
        });

        // Verify metrics are populated.
        let m = state.get_metrics().expect("metrics should be present");
        assert!(m.total_requests > 0);
        assert!(m.current_rps > 0.0);
        assert_eq!(m.service_time_p99_ms, 15.0);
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
