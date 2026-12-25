use std::time::Duration;

use netanvil_metrics::histogram::quantile_ns;
use netanvil_metrics::{AggregateMetrics, LatencyHistograms};
use netanvil_types::{
    Counts, FastOpenCounts, HeaderCounts, LossRange, PacketCounterDeltas, SaturationInfo, Waited,
};
use serde::Serialize;

/// Final test results returned after a load test completes.
///
/// Serializable to JSON for machine-readable output (`--output json`).
/// Duration fields are serialized as fractional seconds for easy consumption.
#[derive(Debug, Clone, Default, Serialize)]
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
    /// When the last of these requests was sent, in the same time as `duration`.
    #[serde(skip)]
    pub last_sent: Duration,
    /// Response time percentiles: from the intended send time to completion,
    /// including any delay inside the client. Only of requests that succeeded;
    /// `None` if none did.
    #[serde(serialize_with = "ser_optional_secs")]
    pub latency_p50: Option<Duration>,
    #[serde(serialize_with = "ser_optional_secs")]
    pub latency_p90: Option<Duration>,
    #[serde(serialize_with = "ser_optional_secs")]
    pub latency_p99: Option<Duration>,
    #[serde(serialize_with = "ser_optional_secs")]
    pub latency_max: Option<Duration>,
    /// Responses that took longer than the largest trackable latency. They are
    /// recorded as that maximum.
    pub latency_overflow_count: u64,
    /// Service time percentiles: the same requests, measured from the start of
    /// execution. The gap to the response time is delay caused by the client.
    #[serde(serialize_with = "ser_optional_secs")]
    pub service_time_p50: Option<Duration>,
    #[serde(serialize_with = "ser_optional_secs")]
    pub service_time_p90: Option<Duration>,
    #[serde(serialize_with = "ser_optional_secs")]
    pub service_time_p99: Option<Duration>,
    #[serde(serialize_with = "ser_optional_secs")]
    pub service_time_max: Option<Duration>,
    /// Requests that failed because they took longer than the request timeout.
    /// This and the following four add up to `total_errors`.
    pub timeouts: u64,
    /// Requests that the target answered with an error.
    pub rejected: u64,
    /// Requests for which there was no connection to the target.
    pub not_connected: u64,
    /// Requests whose exchange with the target failed, e.g. by a reset.
    pub broken: u64,
    /// Requests that the load generator could not issue.
    pub client_errors: u64,
    /// Requests that waited in vain, whatever became of them: some of the errors
    /// above, all `abandoned_requests`, and those not sent at the in-flight limit.
    /// The latencies do not include them, but pass/fail criteria count them as
    /// slower than all others.
    pub unanswered: u64,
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
    /// Replies more than there were requests, in UDP tests that match replies
    /// by socket. Others like them may have been taken for the reply to a lost
    /// datagram, which nobody notices.
    pub packets_surplus: u64,
    /// The fraction of datagrams without a reply, among those that were
    /// answered, lost or given up. `None` if there are none, as in tests of
    /// other protocols.
    pub packet_loss: Option<LossRange>,
    /// What came of opening connections with TCP Fast Open. `None` if the test
    /// does not do that, or if no request on a new connection was answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_fast_open: Option<FastOpenCounts>,
    pub request_rate: f64,
    /// `None` if no request has completed.
    pub error_rate: Option<f64>,
    /// Total bytes sent across all cores.
    pub total_bytes_sent: u64,
    /// Total bytes received across all cores.
    pub total_bytes_received: u64,
    /// Send throughput in megabits per second.
    pub throughput_send_mbps: f64,
    /// Receive throughput in megabits per second.
    pub throughput_recv_mbps: f64,
    /// How often each value of the tracked response headers occurred.
    #[serde(skip_serializing_if = "HeaderCounts::is_empty")]
    pub response_header_values: HeaderCounts,
    /// Responses whose body did not have the MD5 in their Content-MD5 header.
    /// Always 0 if that is not checked.
    pub md5_mismatches: u64,
    /// Requests missing in the event log, because it could not be written fast
    /// enough or at all.
    pub event_log_drops: u64,
    /// Threads that did not stop in time and were left behind. If there are
    /// any, the result lacks what they did since their last report.
    pub stuck_threads: usize,
    /// Why this is not the complete result of the test that was asked for. Such
    /// a test has not passed.
    #[serde(rename = "error", skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
    /// What went wrong with the control of the rate, and whether somebody held it.
    /// Becomes part of the notes of the verdict.
    #[serde(skip)]
    pub rate_warnings: Vec<String>,
    /// Client/server saturation assessment over the entire test.
    pub saturation: SaturationInfo,
    /// Limits of the machine that may have influenced the test, and what can be
    /// done about them. For people to read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Sampled reads whose data had arrived on the CPU of the worker, and on
    /// another one.
    #[serde(skip)]
    pub received_on_cpu: (u64, u64),
    /// How many I/O workers sent the requests.
    #[serde(skip)]
    pub workers: usize,
    /// The counters above, for merging with other results.
    #[serde(skip)]
    pub counts: Counts,
    /// What the percentiles were read from, for merging with other results.
    #[serde(skip)]
    pub histograms: LatencyHistograms,
}

impl TestResult {
    /// `duration` is the time during which the requests of `total` were due.
    pub(crate) fn new(
        total: &AggregateMetrics,
        duration: Duration,
        workers: usize,
        saturation: SaturationInfo,
        stuck_threads: usize,
        incomplete: Option<String>,
    ) -> Self {
        let counts = total.counts();
        let secs = duration.as_secs_f64().max(0.001);
        let histograms = total.histograms();
        let packets = total.packet_counters();
        let nanos = |ns: Option<u64>| ns.map(Duration::from_nanos);
        let response = |q| nanos(quantile_ns(&histograms.response_time, q));
        let service = |q| nanos(quantile_ns(&histograms.service_time, q));

        TestResult {
            total_requests: counts.requests,
            total_errors: counts.errors,
            generator_errors: counts.generator_errors,
            duration,
            last_sent: Duration::ZERO,
            latency_p50: response(0.50),
            latency_p90: response(0.90),
            latency_p99: response(0.99),
            latency_max: response(1.0),
            latency_overflow_count: total.latency_overflow_count(),
            service_time_p50: service(0.50),
            service_time_p90: service(0.90),
            service_time_p99: service(0.99),
            service_time_max: service(1.0),
            timeouts: counts.timeouts,
            rejected: counts.rejected,
            not_connected: counts.not_connected,
            broken: counts.broken(),
            client_errors: counts.client_errors,
            unanswered: Waited::new(&counts, total.abandoned_requests()).unanswered,
            abandoned_requests: total.abandoned_requests(),
            packets_sent: packets.sent,
            packets_received: packets.received,
            packets_lost: packets.lost,
            packets_given_up: packets.given_up,
            packets_surplus: packets.surplus,
            packet_loss: packets.loss(),
            tcp_fast_open: counts.fast_open.any(),
            request_rate: counts.requests as f64 / secs,
            error_rate: counts.error_rate(),
            total_bytes_sent: counts.bytes_sent,
            total_bytes_received: counts.bytes_received,
            throughput_send_mbps: counts.bytes_sent as f64 * 8.0 / secs / 1e6,
            throughput_recv_mbps: counts.bytes_received as f64 * 8.0 / secs / 1e6,
            response_header_values: total.header_counts().clone(),
            md5_mismatches: counts.md5_mismatches,
            event_log_drops: counts.event_log_drops,
            stuck_threads,
            incomplete,
            rate_warnings: Vec::new(),
            saturation,
            warnings: Vec::new(),
            received_on_cpu: (total.cpu_affinity_hits(), total.cpu_affinity_misses()),
            workers,
            counts,
            histograms: histograms.clone(),
        }
    }

    /// The packet counters in one piece.
    pub fn packets(&self) -> PacketCounterDeltas {
        PacketCounterDeltas {
            sent: self.packets_sent,
            received: self.packets_received,
            lost: self.packets_lost,
            given_up: self.packets_given_up,
            surplus: self.packets_surplus,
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

fn ser_optional_secs<S: serde::Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    match d {
        Some(d) => ser_duration_secs(d, s),
        None => s.serialize_none(),
    }
}
