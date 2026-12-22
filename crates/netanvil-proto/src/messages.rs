//! JSON bodies of the control and agent HTTP APIs.

use netanvil_types::{NodeId, RemoteMetrics, SaturationInfo};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TestStatus {
    pub state: String,
    pub elapsed_secs: f64,
    pub remaining_secs: f64,
    pub target_rps: f64,
    pub current_rps: f64,
    pub total_requests: u64,
    pub total_errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MetricsView {
    pub current_rps: f64,
    pub target_rps: f64,
    pub total_requests: u64,
    pub total_errors: u64,
    pub error_rate: f64,
    pub latency_p50_ms: f64,
    pub latency_p90_ms: f64,
    pub latency_p99_ms: f64,
    /// Latency without the time that requests waited inside the client.
    #[serde(default)]
    pub service_time_p50_ms: f64,
    #[serde(default)]
    pub service_time_p90_ms: f64,
    #[serde(default)]
    pub service_time_p99_ms: f64,
    pub elapsed_secs: f64,
    pub remaining_secs: f64,
    /// Total bytes sent across all cores (cumulative).
    #[serde(default)]
    pub bytes_sent: u64,
    /// Total bytes received across all cores (cumulative).
    #[serde(default)]
    pub bytes_received: u64,
    /// Send throughput in megabits per second.
    #[serde(default)]
    pub throughput_send_mbps: f64,
    /// Receive throughput in megabits per second.
    #[serde(default)]
    pub throughput_recv_mbps: f64,
    /// Cumulative histogram buckets: (upper_bound_seconds, cumulative_count).
    /// Standard Prometheus bucket boundaries.
    #[serde(default)]
    pub latency_buckets: Vec<(f64, u64)>,
    /// Client/server saturation assessment.
    #[serde(default)]
    pub saturation: SaturationInfo,
    /// Protocol-level packets sent (cumulative).
    #[serde(default)]
    pub packets_sent: u64,
    /// Protocol-level packets received (cumulative).
    #[serde(default)]
    pub packets_received: u64,
    /// Protocol-level packets declared lost (cumulative).
    #[serde(default)]
    pub packets_lost: u64,
    /// Requests that completed due to timeout (cumulative).
    /// Tracked separately because timeout "latency" is the timeout duration,
    /// not the server's response time, and is excluded from the histogram.
    #[serde(default)]
    pub timeout_count: u64,
    /// Requests that were never sent because the generator failed to produce
    /// them (cumulative). Not part of `total_requests` or `total_errors`.
    #[serde(default)]
    pub generator_errors: u64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ApiResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ApiResponse {
    pub fn success() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateRateRequest {
    pub rps: f64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateTargetsRequest {
    pub targets: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateMetadataRequest {
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PushSignalRequest {
    pub name: String,
    pub value: f64,
}

/// The part of an agent's `GET /metrics` response that the leader uses.
///
/// Every field defaults to zero, so the "no metrics yet" response an agent
/// gives before its first tick reads as an idle node rather than as a failure.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentMetrics {
    pub current_rps: f64,
    pub target_rps: f64,
    pub total_requests: u64,
    pub total_errors: u64,
    pub error_rate: f64,
    pub latency_p50_ms: f64,
    pub latency_p90_ms: f64,
    pub latency_p99_ms: f64,
    pub saturation: SaturationInfo,
    pub timeout_count: u64,
    pub generator_errors: u64,
}

impl AgentMetrics {
    /// Attribute these metrics to `node_id`.
    pub fn into_remote(self, node_id: NodeId) -> RemoteMetrics {
        RemoteMetrics {
            node_id,
            current_rps: self.current_rps,
            target_rps: self.target_rps,
            total_requests: self.total_requests,
            total_errors: self.total_errors,
            error_rate: self.error_rate,
            latency_p50_ms: self.latency_p50_ms,
            latency_p90_ms: self.latency_p90_ms,
            latency_p99_ms: self.latency_p99_ms,
            timeout_count: self.timeout_count,
            generator_errors: self.generator_errors,
            in_flight_drops: self.saturation.in_flight_drops,
            in_flight_count: self.saturation.in_flight_count,
            in_flight_capacity: self.saturation.in_flight_capacity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_metrics_read_as_zero() {
        let body = serde_json::to_string(&ApiResponse::error("no metrics yet")).unwrap();
        let metrics: AgentMetrics = serde_json::from_str(&body).unwrap();
        let remote = metrics.into_remote(NodeId("a".into()));
        assert_eq!(remote.total_requests, 0);
        assert_eq!(remote.current_rps, 0.0);
    }

    #[test]
    fn agent_metrics_reads_a_metrics_view() {
        let view = MetricsView {
            current_rps: 99.5,
            target_rps: 100.0,
            total_requests: 1000,
            total_errors: 3,
            error_rate: 0.003,
            latency_p50_ms: 1.0,
            latency_p90_ms: 2.0,
            latency_p99_ms: 3.0,
            service_time_p50_ms: 0.0,
            service_time_p90_ms: 0.0,
            service_time_p99_ms: 0.0,
            elapsed_secs: 10.0,
            remaining_secs: 0.0,
            bytes_sent: 0,
            bytes_received: 0,
            throughput_send_mbps: 0.0,
            throughput_recv_mbps: 0.0,
            // The overflow bucket has no JSON number; it must not get in the way.
            latency_buckets: vec![(f64::INFINITY, 1000)],
            saturation: SaturationInfo {
                in_flight_drops: 7,
                ..Default::default()
            },
            packets_sent: 0,
            packets_received: 0,
            packets_lost: 0,
            timeout_count: 2,
            generator_errors: 4,
        };
        let json = serde_json::to_string(&view).unwrap();
        let remote = serde_json::from_str::<AgentMetrics>(&json)
            .unwrap()
            .into_remote(NodeId("a".into()));
        assert_eq!(remote.total_requests, 1000);
        assert_eq!(remote.latency_p99_ms, 3.0);
        assert_eq!(remote.in_flight_drops, 7);
        assert_eq!(remote.timeout_count, 2);
        assert_eq!(remote.generator_errors, 4);
    }
}
