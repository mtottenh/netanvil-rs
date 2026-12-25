//! Lightweight HTTP server for the distributed leader node.
//!
//! Exposes `/metrics/prometheus` with aggregated metrics from all agents,
//! giving Prometheus a single scrape target instead of N individual agents.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use netanvil_proto::{prometheus, LiveView};
use netanvil_serve::{route, Permission, Routes, Service};

/// Shared state updated by the coordinator's progress callback.
#[derive(Clone)]
pub struct LeaderMetricsState {
    inner: Arc<Mutex<Option<LiveView>>>,
}

impl Default for LeaderMetricsState {
    fn default() -> Self {
        Self::new()
    }
}

impl LeaderMetricsState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
        }
    }

    /// Called from the coordinator's on_progress callback each tick.
    pub fn update(&self, progress: &LiveView) {
        *self.inner.lock().unwrap() = Some(progress.clone());
    }

    /// No test runs any more. The counters stay until the next one starts, but
    /// nothing has a rate or a latency.
    pub fn test_ended(&self) {
        if let Some(last) = &mut *self.inner.lock().unwrap() {
            last.end();
        }
    }

    pub fn snapshot(&self) -> Option<LiveView> {
        self.inner.lock().unwrap().clone()
    }
}

/// A tiny HTTP server exposing aggregated Prometheus metrics on the leader.
pub struct LeaderServer {
    state: LeaderMetricsState,
}

impl LeaderServer {
    pub fn new(state: LeaderMetricsState) -> Self {
        Self { state }
    }

    /// Serve metrics. Async — call from a shared tokio runtime.
    pub async fn serve(self, service: Service) -> std::io::Result<()> {
        let metrics = Permission::ReadMetrics;
        let routes = Routes::default()
            .add(metrics, route!(get_metrics_prometheus))
            .add(metrics, route!(get_metrics))
            .with_state(self.state);
        service.serve(routes).await
    }
}

/// The same as `/metrics/prometheus`.
#[utoipa::path(get, path = "/metrics",
    responses((status = 200, body = String, content_type = "text/plain")),
    tag = "system")]
async fn get_metrics(state: State<LeaderMetricsState>) -> impl IntoResponse {
    get_metrics_prometheus(state).await
}

/// The numbers of the latest test and of each agent, for Prometheus.
#[utoipa::path(get, path = "/metrics/prometheus",
    responses((status = 200, body = String, content_type = "text/plain")),
    tag = "system")]
pub(crate) async fn get_metrics_prometheus(
    State(state): State<LeaderMetricsState>,
) -> impl IntoResponse {
    let last = state.inner.lock().unwrap();
    let body = prometheus::write(last.as_ref(), Some("leader"));
    ([(header::CONTENT_TYPE, prometheus::CONTENT_TYPE)], body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_proto::live::Window;

    #[test]
    fn after_a_test_its_counters_remain() {
        let state = LeaderMetricsState::new();
        state.test_ended();
        assert!(state.snapshot().is_none());
        let mut view = LiveView {
            window: Some(Window::default()),
            ..Default::default()
        };
        view.totals.total_requests = 5000;
        state.update(&view);
        assert_eq!(state.snapshot(), Some(view));
        state.test_ended();
        let last = state.snapshot().unwrap();
        assert_eq!((last.totals.total_requests, last.window), (5000, None));
    }
}
