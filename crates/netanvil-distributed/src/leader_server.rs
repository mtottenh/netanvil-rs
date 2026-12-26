//! Lightweight HTTP server for the distributed leader node.
//!
//! Exposes `/metrics/prometheus` with aggregated metrics from all agents,
//! giving Prometheus a single scrape target instead of N individual agents.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::response::Response;
use netanvil_proto::prometheus::{self, KnownAgent};
use netanvil_proto::LiveView;
use netanvil_serve::{
    route, unix_seconds, ClientTls, Kind, LargeAnswers, OwnCertificate, Permission, Refused,
    Routes, Service,
};

use crate::agents::AgentStatus;

/// Shared state updated by the coordinator's progress callback.
#[derive(Clone)]
pub struct LeaderMetricsState {
    inner: Arc<Mutex<Option<LiveView>>>,
    agents: Arc<Mutex<Vec<AgentStatus>>>,
    /// With which the leader is a client of the agents.
    tls: Arc<dyn ClientTls>,
}

impl LeaderMetricsState {
    /// `tls` has the certificate of the leader.
    pub fn new(tls: Arc<dyn ClientTls>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            agents: Arc::default(),
            tls,
        }
    }

    /// The agents as last seen, during a test or between two of them.
    pub fn agents(&self) -> &Arc<Mutex<Vec<AgentStatus>>> {
        &self.agents
    }

    /// What would keep a test that takes so long from being started now: this leader has to be
    /// able to use each agent, and the certificate of each has to last, as does its own.
    /// Nothing is known about an agent before the first look at it.
    pub(crate) fn obstacles(&self, time: Duration) -> Vec<String> {
        let own = self.tls.lasts(time).err();
        let own = own.map(|why| format!("this leader: {why}"));
        let agents = self.agents.lock().unwrap();
        let of_agents = agents.iter().filter_map(|agent| {
            let is_too_short = || {
                let certificate = agent.certificate.as_ref()?;
                self.tls.server_lasts(&certificate.der, time).err()
            };
            let why = agent.error.clone().or_else(is_too_short)?;
            Some(format!("{}: {why}", agent.addr))
        });
        own.into_iter().chain(of_agents).collect()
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

    /// In the text format of Prometheus.
    fn exposition(&self) -> String {
        let test = prometheus::write(self.inner.lock().unwrap().as_ref(), Some("leader"));
        let agents = self.agents.lock().unwrap();
        // It has only a name of its own if it has answered.
        let known = agents.iter().filter(|agent| agent.last_seen.is_some());
        let until = |agent: &AgentStatus| Some(unix_seconds(agent.certificate.as_ref()?.until));
        let known = known.map(|agent| KnownAgent {
            id: &agent.id.0,
            certificate_until: until(agent),
            unknown_uses: agent.unknown_uses,
        });
        test + &*prometheus::write_agents(&known.collect::<Vec<_>>())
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
            .add_large(metrics, route!(get_metrics_prometheus))
            .add_large(metrics, route!(get_metrics))
            .with_state(self.state);
        service.serve(routes).await
    }
}

/// The same as `/metrics/prometheus`.
#[utoipa::path(get, path = "/metrics",
    responses((status = 200, body = String, content_type = "text/plain")),
    tag = "system")]
async fn get_metrics(
    state: State<LeaderMetricsState>,
    own: OwnCertificate,
    answers: LargeAnswers,
) -> Result<Response, Refused> {
    get_metrics_prometheus(state, own, answers).await
}

/// The numbers of the latest test and of each agent, and when the certificates in use end,
/// for Prometheus.
#[utoipa::path(get, path = "/metrics/prometheus",
    responses((status = 200, body = String, content_type = "text/plain")),
    tag = "system")]
pub(crate) async fn get_metrics_prometheus(
    State(state): State<LeaderMetricsState>,
    own: OwnCertificate,
    answers: LargeAnswers,
) -> Result<Response, Refused> {
    // It has a few lines for each agent.
    let text = move || state.exposition() + &*own.exposition(&[(Kind::Leader, state.tls.until())]);
    answers.make_text(prometheus::CONTENT_TYPE, text).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    use netanvil_certs::testing;
    use netanvil_proto::live::Window;
    use netanvil_types::NodeId;

    use crate::AgentCertificate;

    fn state() -> LeaderMetricsState {
        LeaderMetricsState::new(testing::client(Kind::Leader, Kind::Agent))
    }

    #[test]
    fn after_a_test_its_counters_remain() {
        let state = state();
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

    #[test]
    fn a_test_would_fail_with_an_agent_that_cannot_be_used() {
        let state = state();
        let refuses = AgentStatus {
            error: Some("your certificate has been revoked".into()),
            ..AgentStatus::unknown("a:1")
        };
        *state.agents().lock().unwrap() = vec![refuses, AgentStatus::unknown("b:1")];
        let obstacles = state.obstacles(Duration::from_secs(60));
        assert_eq!(obstacles, ["a:1: your certificate has been revoked"]);
    }

    /// There has not been a test yet, but the leader looks at its agents all the time.
    #[test]
    fn prometheus_has_what_is_known_about_the_agents() {
        let state = state();
        let known = AgentStatus {
            id: NodeId("agent-1".into()),
            certificate: Some(AgentCertificate {
                name: None,
                until: UNIX_EPOCH + Duration::from_secs(2_000_000_000),
                der: Vec::new(),
            }),
            last_seen: Some(UNIX_EPOCH),
            unknown_uses: 2,
            ..AgentStatus::unknown("a:1")
        };
        *state.agents().lock().unwrap() = vec![known, AgentStatus::unknown("b:1")];
        let body = state.exposition();
        for line in [
            "netanvil_node_certificate_end_timestamp_seconds{node_id=\"agent-1\"} 2000000000",
            "netanvil_node_unknown_uses_total{node_id=\"agent-1\"} 2",
        ] {
            assert!(body.lines().any(|l| l == line), "{line} not in {body}");
        }
        // It has not said its name yet.
        assert!(!body.contains("b:1"), "{body}");
    }
}
