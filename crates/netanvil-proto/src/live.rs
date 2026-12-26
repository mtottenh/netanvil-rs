//! A running test, as programs read it: `GET /metrics` of a test and of an agent, and
//! `GET /tests/{id}/metrics` of a leader.
//!
//! The totals have the names and the meaning that they have in the
//! [result](crate::result). What belongs to the latest window is in an object of its own,
//! because the same names mean something else there.

use netanvil_metrics::LatencyBuckets;
use netanvil_types::{ControllerMetric, MetricsSummary};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::result::{ms, Part, SaturationSection, Totals};

/// How a test is going, or how it went if it is over.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LiveView {
    pub elapsed_secs: f64,
    pub remaining_secs: f64,
    pub target_rps: f64,
    /// Since the end of the warmup.
    #[serde(flatten)]
    pub totals: Totals,
    /// What happened in the latest window. `null` after the end of the test.
    pub window: Option<Window>,
    /// The agents of the test. Missing if there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<LiveAgent>>,
    /// Latencies since the end of the warmup, for Prometheus.
    #[serde(skip)]
    pub latencies: LatencyBuckets,
    /// Metrics of the rate controller, for Prometheus.
    #[serde(skip)]
    pub controller_state: Vec<ControllerMetric>,
}

/// What happened between two looks at the workers, a control interval apart.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Window {
    /// Completed requests per second.
    pub request_rate_rps: f64,
    /// The part of them that failed, `null` if there were none.
    pub error_ratio: Option<f64>,
    /// Latencies of the requests that succeeded, from the time when they were due. `null`
    /// if none did.
    pub latency_p50_ms: Option<f64>,
    pub latency_p90_ms: Option<f64>,
    pub latency_p99_ms: Option<f64>,
    /// Of the same requests, without the delay inside the load generator.
    pub service_time_p50_ms: Option<f64>,
    pub service_time_p90_ms: Option<f64>,
    pub service_time_p99_ms: Option<f64>,
    pub throughput_send_mbps: Option<f64>,
    pub throughput_recv_mbps: Option<f64>,
    /// Requests that are outstanding at its end.
    pub in_flight: u64,
    /// How many can be, `null` if that is not limited.
    pub in_flight_limit: Option<u64>,
    /// Whether the load generator or the target was the bottleneck.
    pub saturation: SaturationSection,
}

/// An agent of a running test.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LiveAgent {
    /// What the agent calls itself.
    pub id: String,
    /// Whether it generates load.
    pub active: bool,
    pub total_requests: u64,
    pub total_errors: u64,
    /// The last rate that the leader asked for, 0 if it is not active.
    pub target_rps: f64,
    /// `null` if it is not active, or has not reported yet.
    pub window: Option<AgentWindow>,
    /// When its certificate ends, in seconds since 1970, for Prometheus.
    #[serde(skip)]
    pub certificate_until: Option<u64>,
}

/// What an agent did in its latest window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AgentWindow {
    pub request_rate_rps: f64,
    pub latency_p99_ms: Option<f64>,
}

impl Window {
    /// `in_flight_capacity` is 0 if there is no limit.
    pub fn new(
        summary: &MetricsSummary,
        in_flight: u64,
        in_flight_capacity: u64,
        saturation: SaturationSection,
    ) -> Self {
        let mbps = |bytes: Option<f64>| bytes.map(|bytes| bytes * 8.0 / 1e6);
        Self {
            request_rate_rps: summary.request_rate,
            error_ratio: summary.error_rate,
            latency_p50_ms: ms(summary.latency_p50_ns),
            latency_p90_ms: ms(summary.latency_p90_ns),
            latency_p99_ms: ms(summary.latency_p99_ns),
            service_time_p50_ms: ms(summary.service_time_p50_ns),
            service_time_p90_ms: ms(summary.service_time_p90_ns),
            service_time_p99_ms: ms(summary.service_time_p99_ns),
            throughput_send_mbps: mbps(summary.throughput_send_bps),
            throughput_recv_mbps: mbps(summary.throughput_recv_bps),
            in_flight,
            in_flight_limit: (in_flight_capacity > 0).then_some(in_flight_capacity),
            saturation,
        }
    }
}

impl LiveView {
    /// The test is over. Totals and counters stay, but nothing has a rate or a latency any
    /// more.
    pub fn end(&mut self) {
        self.remaining_secs = 0.0;
        self.target_rps = 0.0;
        self.window = None;
        self.controller_state.retain(ControllerMetric::is_counter);
        for agent in self.agents.iter_mut().flatten() {
            agent.active = false;
            agent.target_rps = 0.0;
            agent.window = None;
        }
    }
}

/// What one of several nodes said about its latest window.
pub struct NodePart {
    pub saturation: SaturationSection,
    /// Those that it completed in this window.
    pub requests: u64,
    /// Those of them that succeeded.
    pub successful: u64,
    pub dropped: u64,
    pub workers: u64,
}

impl SaturationSection {
    /// The latest windows of several nodes together.
    pub fn of_windows(nodes: &[NodePart]) -> Self {
        let parts = nodes.iter().map(|node| Part {
            section: &node.saturation,
            requests: node.requests,
            successful: node.successful,
            dropped: node.dropped,
            workers: Some(node.workers),
        });
        Self::merged(&parts.collect::<Vec<_>>())
    }
}
