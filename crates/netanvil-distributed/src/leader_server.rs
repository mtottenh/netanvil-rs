//! Lightweight HTTP server for the distributed leader node.
//!
//! Exposes `/metrics/prometheus` with aggregated metrics from all agents,
//! giving Prometheus a single scrape target instead of N individual agents.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use netanvil_serve::{
    route, unix_seconds, ClientTls, Kind, OwnCertificate, Permission, Routes, Service,
};

use crate::agents::AgentStatus;
use crate::coordinator::{DistributedProgressUpdate, NodeProgress};

/// Shared state updated by the coordinator's progress callback.
#[derive(Clone)]
pub struct LeaderMetricsState {
    inner: Arc<Mutex<Option<DistributedProgressUpdate>>>,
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

    /// What would keep a test that takes so long from being started now: its certificate
    /// has to last for each agent, and that of this leader too. Nothing is known about an
    /// agent that has not answered yet.
    pub(crate) fn too_short(&self, time: Duration) -> Vec<String> {
        let own = self.tls.lasts(time).err();
        let own = own.map(|why| format!("this leader: {why}"));
        let agents = self.agents.lock().unwrap();
        let of_agents = agents.iter().filter_map(|agent| {
            let certificate = agent.certificate.as_ref()?;
            let why = self.tls.server_lasts(&certificate.der, time).err()?;
            Some(format!("{}: {why}", agent.addr))
        });
        own.into_iter().chain(of_agents).collect()
    }

    /// Called from the coordinator's on_progress callback each tick.
    pub fn update(&self, progress: &DistributedProgressUpdate) {
        *self.inner.lock().unwrap() = Some(progress.clone());
    }

    /// No test runs any more. The counters stay until the next one starts, but
    /// nothing has a rate or a latency.
    pub fn test_ended(&self) {
        let mut inner = self.inner.lock().unwrap();
        let Some(last) = &mut *inner else { return };
        last.window = Default::default();
        last.target_rps = 0.0;
        last.active_nodes = 0;
        last.controller_state.clear();
        for node in &mut last.per_node {
            node.active = false;
            node.current_rps = 0.0;
            node.target_rps = 0.0;
            node.latency_p99_ns = None;
        }
    }

    pub fn snapshot(&self) -> Option<DistributedProgressUpdate> {
        self.inner.lock().unwrap().clone()
    }

    /// In the text format of Prometheus.
    fn exposition(&self) -> String {
        let test = match self.snapshot() {
            Some(p) => format_prometheus(&p),
            None => "# No metrics available yet\n".to_string(),
        };
        test + &format_agents(&self.agents.lock().unwrap())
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
async fn get_metrics(state: State<LeaderMetricsState>, own: OwnCertificate) -> impl IntoResponse {
    get_metrics_prometheus(state, own).await
}

/// The numbers of the latest test and of each agent, and when the certificates in use end,
/// for Prometheus.
#[utoipa::path(get, path = "/metrics/prometheus",
    responses((status = 200, body = String, content_type = "text/plain")),
    tag = "system")]
pub(crate) async fn get_metrics_prometheus(
    State(state): State<LeaderMetricsState>,
    own: OwnCertificate,
) -> impl IntoResponse {
    let body = state.exposition() + &own.exposition(&[(Kind::Leader, state.tls.until())]);
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

/// Format aggregated distributed metrics as Prometheus text exposition.
fn format_prometheus(p: &DistributedProgressUpdate) -> String {
    let mut out = String::with_capacity(4096);
    let c = &p.counts;
    let w = &p.window;
    let secs = |ns: Option<u64>| ns.map(|ns| format!("{:.6}", ns as f64 / 1e9));

    for (name, help, value) in [
        (
            "requests",
            "Total requests sent across all agents.",
            c.requests,
        ),
        ("errors", "Total errors across all agents.", c.errors),
        (
            "timeouts",
            "Requests that timed out. Part of the errors.",
            c.timeouts,
        ),
        (
            "generator_errors",
            "Requests never sent because the generator failed.",
            c.generator_errors,
        ),
        (
            "in_flight_drops",
            "Requests not sent because too many were outstanding.",
            c.in_flight_drops,
        ),
    ] {
        let name = format!("netanvil_{name}_total");
        family(
            &mut out,
            &name,
            "counter",
            help,
            [("leader", Some(value.to_string()))],
        );
    }

    for (name, help, value) in [
        (
            "request_rate",
            "Current aggregate requests per second.",
            Some(format!("{:.1}", w.request_rate)),
        ),
        (
            "target_rps",
            "Target requests per second (total).",
            Some(format!("{:.1}", p.target_rps)),
        ),
        (
            "error_rate",
            "Aggregate error rate (0-1).",
            c.error_rate().map(|rate| format!("{rate:.6}")),
        ),
        (
            "elapsed_seconds",
            "Test elapsed time.",
            Some(format!("{:.1}", p.elapsed.as_secs_f64())),
        ),
        (
            "active_nodes",
            "Number of active agent nodes.",
            Some(p.active_nodes.to_string()),
        ),
        // Missing when nothing completed in the latest window.
        (
            "latency_p50_seconds",
            "50th percentile latency of all agents together.",
            secs(w.latency_p50_ns),
        ),
        (
            "latency_p90_seconds",
            "90th percentile latency of all agents together.",
            secs(w.latency_p90_ns),
        ),
        (
            "latency_p99_seconds",
            "99th percentile latency of all agents together.",
            secs(w.latency_p99_ns),
        ),
        (
            "service_time_p50_seconds",
            "50th percentile latency without the wait inside the client.",
            secs(w.service_time_p50_ns),
        ),
        (
            "service_time_p90_seconds",
            "90th percentile latency without the wait inside the client.",
            secs(w.service_time_p90_ns),
        ),
        (
            "service_time_p99_seconds",
            "99th percentile latency without the wait inside the client.",
            secs(w.service_time_p99_ns),
        ),
    ] {
        family(
            &mut out,
            &format!("netanvil_{name}"),
            "gauge",
            help,
            [("leader", value)],
        );
    }

    let nodes = |value: fn(&NodeProgress) -> Option<String>| {
        p.per_node.iter().map(move |n| (n.id.0.as_str(), value(n)))
    };
    family(
        &mut out,
        "netanvil_node_requests_total",
        "counter",
        "Total requests per agent node.",
        nodes(|n| Some(n.counts.requests.to_string())),
    );
    family(
        &mut out,
        "netanvil_node_request_rate",
        "gauge",
        "Current RPS per agent node.",
        nodes(|n| Some(format!("{:.1}", n.current_rps))),
    );
    family(
        &mut out,
        "netanvil_node_active",
        "gauge",
        "Whether the agent node is generating load (0 or 1).",
        nodes(|n| Some(u8::from(n.active).to_string())),
    );
    family(
        &mut out,
        "netanvil_node_latency_p99_seconds",
        "gauge",
        "p99 latency per agent node.",
        nodes(|n| Some(format!("{:.6}", n.latency_p99_ns? as f64 / 1e9))),
    );

    // Controller-specific gauges (e.g., ramp ceiling state)
    for (name, value) in &p.controller_state {
        out.push_str(&format!("# TYPE {name} gauge\n{name} {value}\n"));
    }
    out
}

/// What is known about the agents whether there is a test or not.
fn format_agents(agents: &[AgentStatus]) -> String {
    let mut out = String::new();
    let nodes = |value: fn(&AgentStatus) -> Option<String>| {
        // It has only a name of its own if it has answered.
        let known = agents.iter().filter(|agent| agent.last_seen.is_some());
        known.map(move |agent| (agent.id.0.as_str(), value(agent)))
    };
    family(
        &mut out,
        "netanvil_node_certificate_end_timestamp_seconds",
        "gauge",
        "When the certificate of each agent node ends.",
        nodes(|agent| Some(unix_seconds(agent.certificate.as_ref()?.until).to_string())),
    );
    family(
        &mut out,
        "netanvil_node_unknown_uses_total",
        "counter",
        "How often somebody else has used the agent node in the name of this leader.",
        nodes(|agent| Some(agent.unknown_uses.to_string())),
    );
    out
}

/// Append a metric with one sample per node that has a value.
fn family<'a>(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    samples: impl IntoIterator<Item = (&'a str, Option<String>)>,
) {
    out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
    for (node, value) in samples {
        if let Some(value) = value {
            out.push_str(&format!("{name}{{node_id=\"{node}\"}} {value}\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentCertificate;
    use netanvil_certs::testing;
    use netanvil_proto::cluster::Counts;
    use netanvil_types::{MetricsSummary, NodeId};
    use std::time::UNIX_EPOCH;

    fn node(id: &str, requests: u64, active: bool) -> NodeProgress {
        NodeProgress {
            id: NodeId(id.into()),
            active,
            counts: Counts {
                requests,
                ..Default::default()
            },
            current_rps: 450.0,
            target_rps: 500.0,
            latency_p99_ns: active.then_some(45_000_000),
        }
    }

    fn make_progress() -> DistributedProgressUpdate {
        DistributedProgressUpdate {
            elapsed: Duration::from_secs(5),
            remaining: Duration::from_secs(25),
            target_rps: 1000.0,
            counts: Counts {
                requests: 5000,
                errors: 10,
                timeouts: 3,
                ..Default::default()
            },
            active_nodes: 1,
            window: MetricsSummary {
                request_rate: 930.0,
                latency_p50_ns: Some(5_000_000),
                latency_p99_ns: Some(47_000_000),
                service_time_p99_ns: Some(40_000_000),
                ..Default::default()
            },
            per_node: vec![node("agent-1", 2400, true), node("agent-2", 2600, false)],
            controller_state: vec![("netanvil_ceiling", 7.0)],
        }
    }

    #[test]
    fn prometheus_has_the_values_of_the_cluster() {
        let body = format_prometheus(&make_progress());
        for line in [
            "netanvil_requests_total{node_id=\"leader\"} 5000",
            "netanvil_errors_total{node_id=\"leader\"} 10",
            "netanvil_timeouts_total{node_id=\"leader\"} 3",
            "netanvil_target_rps{node_id=\"leader\"} 1000.0",
            "netanvil_active_nodes{node_id=\"leader\"} 1",
            "netanvil_request_rate{node_id=\"leader\"} 930.0",
            "netanvil_latency_p99_seconds{node_id=\"leader\"} 0.047000",
            "netanvil_latency_p50_seconds{node_id=\"leader\"} 0.005000",
            "netanvil_service_time_p99_seconds{node_id=\"leader\"} 0.040000",
            "netanvil_ceiling 7",
        ] {
            assert!(body.lines().any(|l| l == line), "{line} not in {body}");
        }
        assert!(!body.contains("netanvil_latency_p90_seconds{"), "unknown");
    }

    #[test]
    fn after_a_test_only_the_counters_remain() {
        let state = LeaderMetricsState::new(testing::client(Kind::Leader, Kind::Agent));
        state.test_ended();
        assert!(state.snapshot().is_none());
        state.update(&make_progress());
        state.test_ended();
        let body = format_prometheus(&state.snapshot().unwrap());
        for line in [
            "netanvil_requests_total{node_id=\"leader\"} 5000",
            "netanvil_node_requests_total{node_id=\"agent-1\"} 2400",
            "netanvil_request_rate{node_id=\"leader\"} 0.0",
            "netanvil_target_rps{node_id=\"leader\"} 0.0",
            "netanvil_active_nodes{node_id=\"leader\"} 0",
            "netanvil_node_request_rate{node_id=\"agent-1\"} 0.0",
            "netanvil_node_active{node_id=\"agent-1\"} 0",
        ] {
            assert!(body.lines().any(|l| l == line), "{line} not in {body}");
        }
        assert!(!body.contains("latency_p99_seconds{"), "{body}");
        assert!(!body.contains("netanvil_ceiling"), "{body}");
    }

    #[test]
    fn prometheus_has_the_values_of_each_node() {
        let body = format_prometheus(&make_progress());
        for line in [
            "netanvil_node_requests_total{node_id=\"agent-1\"} 2400",
            "netanvil_node_requests_total{node_id=\"agent-2\"} 2600",
            "netanvil_node_request_rate{node_id=\"agent-1\"} 450.0",
            "netanvil_node_active{node_id=\"agent-2\"} 0",
            "netanvil_node_latency_p99_seconds{node_id=\"agent-1\"} 0.045000",
        ] {
            assert!(body.lines().any(|l| l == line), "{line} not in {body}");
        }
        assert!(!body.contains("seconds{node_id=\"agent-2\"}"), "lost");
    }

    /// There has not been a test yet, but the leader looks at its agents all the time.
    #[test]
    fn prometheus_has_what_is_known_about_the_agents() {
        let state = LeaderMetricsState::new(testing::client(Kind::Leader, Kind::Agent));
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

    #[test]
    fn test_leader_metrics_state_update_and_snapshot() {
        let state = LeaderMetricsState::new(testing::client(Kind::Leader, Kind::Agent));
        assert!(state.snapshot().is_none());
        state.update(&make_progress());
        let snap = state.snapshot().unwrap();
        assert_eq!(snap.counts.requests, 5000);
        assert_eq!(snap.active_nodes, 1);
    }
}
