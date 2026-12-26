//! Results of releases before the format had a number. This is how they wrote them, so
//! nothing here may change.
//!
//! They lack some fields, depending on the release. What is not in the file is not
//! known: 0 would claim that something did not happen.

use netanvil_proto::result::{AgentSection, Figures, Packets, SaturationSection, Totals};
use netanvil_proto::ResultDocument;
use netanvil_types::{
    ClientSignal, FastOpenCounts, HeaderCounts, LossRange, PacketCounterDeltas,
    SaturationAssessment, Verdict, WorkerDrops,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct TestResult {
    total_requests: u64,
    total_errors: u64,
    #[serde(default)]
    timeouts: Option<u64>,
    #[serde(default)]
    rejected: Option<u64>,
    #[serde(default)]
    not_connected: Option<u64>,
    #[serde(default)]
    broken: Option<u64>,
    #[serde(default)]
    client_errors: Option<u64>,
    #[serde(default)]
    generator_errors: Option<u64>,
    #[serde(default)]
    in_flight_drops: Option<u64>,
    #[serde(default)]
    abandoned_requests: Option<u64>,
    #[serde(default)]
    unanswered: Option<u64>,
    #[serde(default)]
    packets: Option<PacketCounterDeltas>,
    #[serde(default)]
    packet_loss: Option<LossRange>,
    #[serde(default)]
    tcp_fast_open: Option<FastOpenCounts>,
    duration_secs: f64,
    request_rate: f64,
    error_rate: Option<f64>,
    latency_p50_ms: Option<f64>,
    latency_p90_ms: Option<f64>,
    latency_p99_ms: Option<f64>,
    #[serde(default)]
    connection_wait_mean_ms: Option<f64>,
    #[serde(default)]
    service_time_p50_ms: Option<f64>,
    #[serde(default)]
    service_time_p90_ms: Option<f64>,
    #[serde(default)]
    service_time_p99_ms: Option<f64>,
    #[serde(default)]
    bytes_sent: Option<u64>,
    #[serde(default)]
    bytes_received: Option<u64>,
    #[serde(default)]
    throughput_send_mbps: Option<f64>,
    #[serde(default)]
    throughput_recv_mbps: Option<f64>,
    #[serde(default)]
    response_header_values: HeaderCounts,
    #[serde(default)]
    md5_mismatches: Option<u64>,
    #[serde(default)]
    event_log_drops: Option<u64>,
    #[serde(default)]
    saturation: Option<SaturationAssessment>,
    #[serde(default)]
    client_signals: Vec<ClientSignal>,
    nodes: Vec<NodeResult>,
    #[serde(default)]
    verdict: Option<Verdict>,
}

#[derive(Deserialize)]
struct NodeResult {
    node_id: String,
    #[serde(default)]
    addr: Option<String>,
    #[serde(default)]
    certificate: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    error: Option<String>,
    total_requests: u64,
    total_errors: u64,
    #[serde(default)]
    timeouts: Option<u64>,
    #[serde(default)]
    generator_errors: Option<u64>,
    #[serde(default)]
    in_flight_drops: Option<u64>,
    #[serde(default)]
    abandoned_requests: Option<u64>,
    current_rps: f64,
    target_rps: f64,
    error_rate: Option<f64>,
    latency_p50_ms: Option<f64>,
    latency_p90_ms: Option<f64>,
    latency_p99_ms: Option<f64>,
    #[serde(default)]
    saturation: Option<SaturationAssessment>,
    #[serde(default)]
    client_signals: Vec<ClientSignal>,
    #[serde(default)]
    workers_behind: Option<u64>,
    #[serde(default)]
    only_some_workers_behind: Option<bool>,
    #[serde(default)]
    worst_workers: Vec<WorkerDrops>,
    #[serde(default)]
    warnings: Vec<String>,
}

/// In the format of today. The `error` is up to the caller, as it was not a part of the
/// result.
pub(super) fn read(result: serde_json::Value) -> serde_json::Result<ResultDocument> {
    serde_json::from_value::<TestResult>(result).map(TestResult::document)
}

impl TestResult {
    fn document(self) -> ResultDocument {
        let agents: Vec<_> = self.nodes.into_iter().map(NodeResult::section).collect();
        let saturation = SaturationSection {
            assessment: self.saturation,
            client_signals: self.client_signals,
            connection_wait_mean_ms: self.connection_wait_mean_ms,
            ..SaturationSection::of_agents(&agents)
        };
        // Tests of other protocols have zeros here.
        let packets = self.packets.and_then(|packets| Packets::new(&packets));
        let failures = self.verdict.as_ref().map(|verdict| verdict.failures);
        ResultDocument {
            figures: Figures {
                duration_secs: Some(self.duration_secs),
                totals: Totals {
                    total_requests: self.total_requests,
                    total_errors: self.total_errors,
                    rejected: self.rejected,
                    not_connected: self.not_connected,
                    timeouts: self.timeouts,
                    broken: self.broken,
                    client_errors: self.client_errors,
                    error_ratio: self.error_rate,
                    first_errors: None,
                    generator_errors: self.generator_errors,
                    in_flight_drops: self.in_flight_drops,
                    // The only place that had them.
                    backpressure_drops: failures.map(|failures| failures.backpressure_drops),
                    abandoned_requests: self.abandoned_requests,
                    unanswered: self.unanswered,
                    bytes_sent: self.bytes_sent,
                    bytes_received: self.bytes_received,
                    packets: packets.map(|packets| Packets {
                        loss_ratio: self.packet_loss,
                        ..packets
                    }),
                    tcp_fast_open: self.tcp_fast_open,
                    md5_mismatches: self.md5_mismatches,
                    event_log_drops: self.event_log_drops,
                },
                request_rate_rps: self.request_rate,
                throughput_send_mbps: self.throughput_send_mbps,
                throughput_recv_mbps: self.throughput_recv_mbps,
                latency_p50_ms: self.latency_p50_ms,
                latency_p90_ms: self.latency_p90_ms,
                latency_p99_ms: self.latency_p99_ms,
                service_time_p50_ms: self.service_time_p50_ms,
                service_time_p90_ms: self.service_time_p90_ms,
                service_time_p99_ms: self.service_time_p99_ms,
                response_header_values: self.response_header_values,
                saturation,
                ..Default::default()
            },
            agents: Some(agents),
            verdict: self.verdict,
            ..Default::default()
        }
    }
}

impl NodeResult {
    fn section(self) -> AgentSection {
        AgentSection {
            id: self.node_id,
            addr: self.addr,
            certificate: self.certificate,
            status: self.status,
            error: self.error,
            target_rps: self.target_rps,
            workers: None,
            figures: Figures {
                duration_secs: None,
                totals: Totals {
                    total_requests: self.total_requests,
                    total_errors: self.total_errors,
                    timeouts: self.timeouts,
                    generator_errors: self.generator_errors,
                    in_flight_drops: self.in_flight_drops,
                    abandoned_requests: self.abandoned_requests,
                    error_ratio: self.error_rate,
                    ..Default::default()
                },
                request_rate_rps: self.current_rps,
                latency_p50_ms: self.latency_p50_ms,
                latency_p90_ms: self.latency_p90_ms,
                latency_p99_ms: self.latency_p99_ms,
                saturation: SaturationSection {
                    assessment: self.saturation,
                    client_signals: self.client_signals,
                    workers_behind: self.workers_behind,
                    only_some_workers_behind: self.only_some_workers_behind,
                    worst_workers: self.workers_behind.map(|_| self.worst_workers),
                    ..Default::default()
                },
                warnings: self.warnings,
                ..Default::default()
            },
        }
    }
}
