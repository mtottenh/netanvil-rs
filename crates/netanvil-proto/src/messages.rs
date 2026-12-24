//! JSON bodies of the control and agent HTTP APIs.

use netanvil_types::{Counts, PacketCounterDeltas, SaturationInfo};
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

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct MetricsView {
    pub current_rps: f64,
    pub target_rps: f64,
    pub total_requests: u64,
    pub total_errors: u64,
    /// Over the whole test. `null` before the first request has completed.
    pub error_rate: Option<f64>,
    /// Latencies of the requests that succeeded in the latest window, `null` if
    /// none did.
    pub latency_p50_ms: Option<f64>,
    pub latency_p90_ms: Option<f64>,
    pub latency_p99_ms: Option<f64>,
    /// Latency without the time that requests waited inside the client.
    #[serde(default)]
    pub service_time_p50_ms: Option<f64>,
    #[serde(default)]
    pub service_time_p90_ms: Option<f64>,
    #[serde(default)]
    pub service_time_p99_ms: Option<f64>,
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
    /// Latencies over the whole test: (upper bound in nanoseconds, cumulative
    /// count). Standard Prometheus bucket boundaries.
    #[serde(default)]
    pub latency_buckets: Vec<(f64, u64)>,
    /// Sum of these latencies in nanoseconds.
    #[serde(default)]
    pub latency_sum_ns: f64,
    /// Requests that the timer thread dropped because a worker was behind
    /// (cumulative). `saturation` has those of the latest window.
    #[serde(default)]
    pub backpressure_drops: u64,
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
    /// Protocol-level packets the client stopped waiting for before it could
    /// tell whether they are lost (cumulative).
    #[serde(default)]
    pub packets_given_up: u64,
    /// Protocol-level responses more than there were messages (cumulative). A
    /// sign that others may have been taken for the response to a lost message.
    #[serde(default)]
    pub packets_surplus: u64,
    /// Requests that completed due to timeout (cumulative). This and the next
    /// four add up to `total_errors`. None of them has a latency.
    #[serde(default)]
    pub timeout_count: u64,
    /// Requests that the target answered with an error (cumulative).
    #[serde(default)]
    pub rejected: u64,
    /// Requests for which there was no connection to the target (cumulative).
    #[serde(default)]
    pub not_connected: u64,
    /// Requests whose exchange with the target failed (cumulative).
    #[serde(default)]
    pub broken: u64,
    /// Requests that the load generator could not issue (cumulative).
    #[serde(default)]
    pub client_errors: u64,
    /// Requests that were never sent because the generator failed to produce
    /// them (cumulative). Not part of `total_requests` or `total_errors`.
    #[serde(default)]
    pub generator_errors: u64,
}

impl MetricsView {
    pub fn set_counts(&mut self, counts: &Counts) {
        self.total_requests = counts.requests;
        self.total_errors = counts.errors;
        self.error_rate = counts.error_rate();
        self.bytes_sent = counts.bytes_sent;
        self.bytes_received = counts.bytes_received;
        self.timeout_count = counts.timeouts;
        self.rejected = counts.rejected;
        self.not_connected = counts.not_connected;
        self.broken = counts.broken();
        self.client_errors = counts.client_errors;
        self.generator_errors = counts.generator_errors;
    }

    pub fn set_packets(&mut self, packets: &PacketCounterDeltas) {
        self.packets_sent = packets.sent;
        self.packets_received = packets.received;
        self.packets_lost = packets.lost;
        self.packets_given_up = packets.given_up;
        self.packets_surplus = packets.surplus;
    }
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
