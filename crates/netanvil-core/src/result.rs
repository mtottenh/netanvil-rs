use std::time::Duration;

use netanvil_metrics::LatencyHistograms;
use netanvil_types::{LossRange, PacketCounterDeltas, SaturationInfo};
use serde::Serialize;

/// Final test results returned after a load test completes.
///
/// Serializable to JSON for machine-readable output (`--output json`).
/// Duration fields are serialized as fractional seconds for easy consumption.
#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    pub total_requests: u64,
    pub total_errors: u64,
    /// Requests that were never sent because the generator failed to produce
    /// them. Not part of `total_requests`, `total_errors` or `error_rate`.
    pub generator_errors: u64,
    /// How long the requests in this result were being sent: without the warmup
    /// and without the wait for the last responses.
    #[serde(serialize_with = "ser_duration_secs")]
    pub duration: Duration,
    /// Response time percentiles: from the intended send time to completion,
    /// including any delay inside the client. Timeouts and requests that failed
    /// before they were sent are not included.
    #[serde(serialize_with = "ser_duration_secs")]
    pub latency_p50: Duration,
    #[serde(serialize_with = "ser_duration_secs")]
    pub latency_p90: Duration,
    #[serde(serialize_with = "ser_duration_secs")]
    pub latency_p99: Duration,
    #[serde(serialize_with = "ser_duration_secs")]
    pub latency_max: Duration,
    /// Responses that took longer than the largest trackable latency. They are
    /// recorded as that maximum.
    pub latency_overflow_count: u64,
    /// Service time percentiles: the same requests, measured from the start of
    /// execution. The gap to the response time is delay caused by the client.
    #[serde(serialize_with = "ser_duration_secs")]
    pub service_time_p50: Duration,
    #[serde(serialize_with = "ser_duration_secs")]
    pub service_time_p90: Duration,
    #[serde(serialize_with = "ser_duration_secs")]
    pub service_time_p99: Duration,
    #[serde(serialize_with = "ser_duration_secs")]
    pub service_time_max: Duration,
    /// Requests that failed because they took longer than the request timeout.
    /// Part of `total_errors`.
    pub timeouts: u64,
    /// Requests that were sent or queued, but had no outcome when the drain
    /// timeout expired. Not part of `total_requests`. If there are
    /// `stuck_threads`, this includes everything they have not reported.
    pub abandoned_requests: u64,
    /// Datagrams sent in UDP and DNS tests. 0 for other protocols.
    pub packets_sent: u64,
    /// Datagrams that were answered.
    pub packets_received: u64,
    /// Datagrams whose reply did not arrive within the request timeout, or
    /// until the drain timeout expired. The latter also count as abandoned
    /// requests, but not as errors. Unlike `packets_sent`, this does not
    /// include datagrams nobody expected a reply to, or that a test without a
    /// drain left unanswered.
    pub packets_lost: u64,
    /// Datagrams the client stopped waiting for before that, to send others.
    /// Whether they would have been answered is not known. Each of these
    /// requests is an error of the client.
    pub packets_given_up: u64,
    /// The fraction of datagrams without a reply, among those that were
    /// answered, lost or given up. `None` if there are none, as in tests of
    /// other protocols.
    pub packet_loss: Option<LossRange>,
    pub request_rate: f64,
    pub error_rate: f64,
    /// Total bytes sent across all cores.
    pub total_bytes_sent: u64,
    /// Total bytes received across all cores.
    pub total_bytes_received: u64,
    /// Send throughput in megabits per second.
    pub throughput_send_mbps: f64,
    /// Receive throughput in megabits per second.
    pub throughput_recv_mbps: f64,
    /// Threads that did not stop in time and were left behind. If there are
    /// any, the result lacks what they did since their last report.
    pub stuck_threads: usize,
    /// Client/server saturation assessment over the entire test.
    pub saturation: SaturationInfo,
    /// What the percentiles were read from, for merging with other results.
    #[serde(skip)]
    pub histograms: LatencyHistograms,
}

impl TestResult {
    /// The packet counters in one piece.
    pub fn packets(&self) -> PacketCounterDeltas {
        PacketCounterDeltas {
            sent: self.packets_sent,
            received: self.packets_received,
            lost: self.packets_lost,
            given_up: self.packets_given_up,
        }
    }

    /// The generator failed every time, so the target was never involved.
    /// Slots that nothing was generated for any more may have been abandoned.
    pub(crate) fn generated_nothing(&self) -> bool {
        self.generator_errors > 0
            && self.total_requests == 0
            && self.saturation.in_flight_count == 0
            && self.saturation.in_flight_drops == 0
            && self.saturation.backpressure_drops == 0
    }
}

fn ser_duration_secs<S: serde::Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_f64(d.as_secs_f64())
}
