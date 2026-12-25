//! JSON bodies of the HTTP APIs for people and scripts: of a test, an agent and a
//! leader daemon.

use netanvil_types::{check_rps, Counts, PacketCounterDeltas, Result, SaturationInfo};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TestStatus {
    /// `running`, also before there are any numbers, `draining` while the test
    /// waits for its last requests and takes no more changes, and `completed`.
    /// An agent also has `starting` while it prepares a test or waits for the
    /// leader to start it, `stuck` if threads of an earlier test keep it from
    /// working, and nothing here if there is no test.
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
    /// Send throughput in megabits per second, on average since the warmup.
    #[serde(default)]
    pub throughput_send_mbps: f64,
    /// Receive throughput in megabits per second, on average since the warmup.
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

/// Body of `PUT /rate` and `PUT /hold`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateRateRequest {
    /// 0 pauses the load.
    pub rps: f64,
}

impl UpdateRateRequest {
    /// The rate, if it is one that a test can have.
    pub fn checked(&self) -> Result<f64> {
        check_rps("rps", self.rps).map(|()| self.rps)
    }
}

/// Answer to `PUT /hold`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct HoldResponse {
    pub ok: bool,
    pub held_rps: f64,
    pub controller_paused: bool,
}

impl HoldResponse {
    pub fn held_at(rps: f64) -> Self {
        Self {
            ok: true,
            held_rps: rps,
            controller_paused: true,
        }
    }
}

/// Answer to `DELETE /hold`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ReleaseResponse {
    pub ok: bool,
    pub resumed: bool,
}

impl ReleaseResponse {
    pub fn resumed() -> Self {
        Self {
            ok: true,
            resumed: true,
        }
    }
}

/// Body of `PUT /controller`. The other fields depend on the action.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateControllerRequest {
    pub action: String,
    #[serde(flatten)]
    #[schema(value_type = Object, additional_properties)]
    pub params: serde_json::Map<String, serde_json::Value>,
}

/// Body of `PUT /targets`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateTargetsRequest {
    pub targets: Vec<String>,
}

/// Body of `PUT /headers`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateMetadataRequest {
    pub headers: Vec<(String, String)>,
}

/// Body of `PUT /signal`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PushSignalRequest {
    pub name: String,
    pub value: f64,
}
