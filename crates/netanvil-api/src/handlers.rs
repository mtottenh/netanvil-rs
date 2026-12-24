use netanvil_proto::{ApiResponse, UpdateRateRequest};
use netanvil_types::{check_headers, Protocol};
use netanvil_types::{check_rps, target::Targets};

use crate::state::SharedState;

/// Check the targets of an update request for the running protocol.
///
/// Host names of the socket protocols are resolved here, off the request
/// path, because a lookup would stall an I/O worker.
pub async fn accept_targets(protocol: Protocol, targets: Vec<String>) -> Result<Targets, String> {
    if targets.is_empty() {
        return Err("targets must not be empty".into());
    }
    tokio::task::spawn_blocking(move || Targets::resolve(targets, protocol))
        .await
        .map_err(|e| format!("target lookup failed: {e}"))?
        .map_err(|e| e.to_string())
}

/// Why the body of a request cannot be used.
pub type Refusal = (axum::http::StatusCode, axum::Json<ApiResponse>);

/// Check the body of a rate or hold request: 0 pauses the load.
pub fn accept_rate(request: &UpdateRateRequest) -> Result<f64, Refusal> {
    match check_rps("rps", request.rps) {
        Ok(()) => Ok(request.rps),
        Err(e) => Err((
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(ApiResponse::error(e.to_string())),
        )),
    }
}

/// Check new headers for the running test.
pub fn accept_headers(
    protocol: Protocol,
    body_length: Option<usize>,
    headers: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, Refusal> {
    match check_headers(protocol, &headers, body_length) {
        Ok(()) => Ok(headers),
        Err(e) => Err((
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(ApiResponse::error(e.to_string())),
        )),
    }
}

/// Build Prometheus text exposition body from shared state.
pub fn build_prometheus_body(state: &SharedState) -> String {
    let node_id = state.get_node_id();
    let label = match &node_id {
        Some(id) => format!("{{node_id=\"{id}\"}}"),
        None => String::new(),
    };

    let m = match state.get_metrics() {
        Some(m) => m,
        None => {
            // Always emit a minimal set of zero-valued metrics so that
            // the node_id label is discoverable by Prometheus at all times.
            let mut out = String::with_capacity(512);
            out.push_str("# HELP netanvil_requests_total Total requests sent.\n");
            out.push_str("# TYPE netanvil_requests_total counter\n");
            out.push_str(&format!("netanvil_requests_total{label} 0\n"));
            out.push_str("# HELP netanvil_errors_total Total errors.\n");
            out.push_str("# TYPE netanvil_errors_total counter\n");
            out.push_str(&format!("netanvil_errors_total{label} 0\n"));
            out.push_str("# HELP netanvil_request_rate Current requests per second.\n");
            out.push_str("# TYPE netanvil_request_rate gauge\n");
            out.push_str(&format!("netanvil_request_rate{label} 0\n"));
            out.push_str("# HELP netanvil_target_rps Target requests per second.\n");
            out.push_str("# TYPE netanvil_target_rps gauge\n");
            out.push_str(&format!("netanvil_target_rps{label} 0\n"));
            out.push_str("# HELP netanvil_error_rate Current error rate (0-1).\n");
            out.push_str("# TYPE netanvil_error_rate gauge\n");
            out.push_str(&format!("netanvil_error_rate{label} 0\n"));
            return out;
        }
    };

    let bucket_prefix = match &node_id {
        Some(id) => format!("{{node_id=\"{id}\",le="),
        None => "{le=".to_string(),
    };

    let mut out = String::with_capacity(2048);

    // Counters
    out.push_str("# HELP netanvil_requests_total Total requests sent.\n");
    out.push_str("# TYPE netanvil_requests_total counter\n");
    out.push_str(&format!(
        "netanvil_requests_total{label} {}\n",
        m.total_requests
    ));

    out.push_str("# HELP netanvil_errors_total Total errors.\n");
    out.push_str("# TYPE netanvil_errors_total counter\n");
    out.push_str(&format!(
        "netanvil_errors_total{label} {}\n",
        m.total_errors
    ));

    out.push_str("# HELP netanvil_failures_total Errors by what became of the request.\n");
    out.push_str("# TYPE netanvil_failures_total counter\n");
    let outcome_prefix = match &node_id {
        Some(id) => format!("{{node_id=\"{id}\",outcome="),
        None => "{outcome=".to_string(),
    };
    for (outcome, count) in [
        ("rejected", m.rejected),
        ("not_connected", m.not_connected),
        ("timed_out", m.timeout_count),
        ("broken", m.broken),
        ("client_error", m.client_errors),
    ] {
        out.push_str(&format!(
            "netanvil_failures_total{outcome_prefix}\"{outcome}\"}} {count}\n"
        ));
    }

    out.push_str(
        "# HELP netanvil_generator_errors_total Requests never sent because the generator failed.\n",
    );
    out.push_str("# TYPE netanvil_generator_errors_total counter\n");
    out.push_str(&format!(
        "netanvil_generator_errors_total{label} {}\n",
        m.generator_errors
    ));

    // Throughput counters
    out.push_str("# HELP netanvil_bytes_sent_total Total bytes sent to targets.\n");
    out.push_str("# TYPE netanvil_bytes_sent_total counter\n");
    out.push_str(&format!(
        "netanvil_bytes_sent_total{label} {}\n",
        m.bytes_sent
    ));

    out.push_str("# HELP netanvil_bytes_received_total Total bytes received from targets.\n");
    out.push_str("# TYPE netanvil_bytes_received_total counter\n");
    out.push_str(&format!(
        "netanvil_bytes_received_total{label} {}\n",
        m.bytes_received
    ));

    // Gauges
    out.push_str("# HELP netanvil_request_rate Current requests per second.\n");
    out.push_str("# TYPE netanvil_request_rate gauge\n");
    out.push_str(&format!(
        "netanvil_request_rate{label} {:.1}\n",
        m.current_rps
    ));

    out.push_str("# HELP netanvil_target_rps Target requests per second.\n");
    out.push_str("# TYPE netanvil_target_rps gauge\n");
    out.push_str(&format!("netanvil_target_rps{label} {:.1}\n", m.target_rps));

    // Missing, not 0, until a request has completed.
    if let Some(error_rate) = m.error_rate {
        out.push_str("# HELP netanvil_error_rate Error rate since the start (0-1).\n");
        out.push_str("# TYPE netanvil_error_rate gauge\n");
        out.push_str(&format!("netanvil_error_rate{label} {error_rate:.6}\n"));
    }

    out.push_str("# HELP netanvil_elapsed_seconds Test elapsed time.\n");
    out.push_str("# TYPE netanvil_elapsed_seconds gauge\n");
    out.push_str(&format!(
        "netanvil_elapsed_seconds{label} {:.1}\n",
        m.elapsed_secs
    ));

    // Latency histogram
    out.push_str("# HELP netanvil_latency_nanoseconds Latency of the successful requests.\n");
    out.push_str("# TYPE netanvil_latency_nanoseconds histogram\n");
    for &(le, count) in &m.latency_buckets {
        if le.is_infinite() {
            out.push_str(&format!(
                "netanvil_latency_nanoseconds_bucket{bucket_prefix}\"+Inf\"}} {count}\n"
            ));
        } else {
            out.push_str(&format!(
                "netanvil_latency_nanoseconds_bucket{bucket_prefix}\"{le}\"}} {count}\n"
            ));
        }
    }
    out.push_str(&format!(
        "netanvil_latency_nanoseconds_count{label} {}\n",
        m.latency_buckets.last().map_or(0, |(_, count)| *count)
    ));
    out.push_str(&format!(
        "netanvil_latency_nanoseconds_sum{label} {:.0}\n",
        m.latency_sum_ns
    ));

    // Latency without client-side delay, of the latest window
    for (name, ms) in [
        ("p50", m.service_time_p50_ms),
        ("p90", m.service_time_p90_ms),
        ("p99", m.service_time_p99_ms),
    ] {
        let Some(ms) = ms else { continue };
        let metric = format!("netanvil_service_time_{name}_seconds");
        out.push_str(&format!(
            "# HELP {metric} Service time {name}: latency without the wait inside the client.\n\
             # TYPE {metric} gauge\n\
             {metric}{label} {:.6}\n",
            ms / 1000.0
        ));
    }

    // Saturation / client health metrics
    let s = &m.saturation;

    out.push_str(
        "# HELP netanvil_backpressure_drops_total Requests dropped (fire channel full).\n",
    );
    out.push_str("# TYPE netanvil_backpressure_drops_total counter\n");
    out.push_str(&format!(
        "netanvil_backpressure_drops_total{label} {}\n",
        m.backpressure_drops
    ));

    // Decomposed scheduling delay components
    out.push_str(
        "# HELP netanvil_timer_delay_mean_nanoseconds Mean time that requests were handed out after they were due.\n",
    );
    out.push_str("# TYPE netanvil_timer_delay_mean_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_timer_delay_mean_nanoseconds{label} {}\n",
        s.timer_delay_mean_ns
    ));

    out.push_str("# HELP netanvil_timer_delay_max_nanoseconds Max time that a request was handed out after it was due, this window.\n");
    out.push_str("# TYPE netanvil_timer_delay_max_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_timer_delay_max_nanoseconds{label} {}\n",
        s.timer_delay_max_ns
    ));

    out.push_str("# HELP netanvil_worker_delay_mean_nanoseconds Mean time that requests, due and handed out, waited for their worker.\n");
    out.push_str("# TYPE netanvil_worker_delay_mean_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_worker_delay_mean_nanoseconds{label} {}\n",
        s.worker_delay_mean_ns
    ));

    out.push_str("# HELP netanvil_worker_delay_max_nanoseconds Max time that a request, due and handed out, waited for its worker, this window.\n");
    out.push_str("# TYPE netanvil_worker_delay_max_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_worker_delay_max_nanoseconds{label} {}\n",
        s.worker_delay_max_ns
    ));

    out.push_str("# HELP netanvil_task_delay_mean_nanoseconds Mean time from when the worker took a request until its task ran.\n");
    out.push_str("# TYPE netanvil_task_delay_mean_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_task_delay_mean_nanoseconds{label} {}\n",
        s.task_delay_mean_ns
    ));

    out.push_str("# HELP netanvil_task_delay_max_nanoseconds Max time from when the worker took a request until its task ran, this window.\n");
    out.push_str("# TYPE netanvil_task_delay_max_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_task_delay_max_nanoseconds{label} {}\n",
        s.task_delay_max_ns
    ));

    out.push_str("# HELP netanvil_scheduling_delay_mean_nanoseconds Mean total scheduling delay (due to started).\n");
    out.push_str("# TYPE netanvil_scheduling_delay_mean_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_scheduling_delay_mean_nanoseconds{label} {}\n",
        s.scheduling_delay_mean_ns
    ));

    out.push_str("# HELP netanvil_scheduling_delay_max_nanoseconds Max total scheduling delay this window.\n");
    out.push_str("# TYPE netanvil_scheduling_delay_max_nanoseconds gauge\n");
    out.push_str(&format!(
        "netanvil_scheduling_delay_max_nanoseconds{label} {}\n",
        s.scheduling_delay_max_ns
    ));

    if let Some(lead) = s.handout_lead_mean_ns {
        out.push_str("# HELP netanvil_handout_lead_mean_nanoseconds Mean time that requests were handed out before they were due (reserve of the timer thread, not a delay).\n");
        out.push_str("# TYPE netanvil_handout_lead_mean_nanoseconds gauge\n");
        out.push_str(&format!(
            "netanvil_handout_lead_mean_nanoseconds{label} {lead}\n"
        ));
    }

    out.push_str(
        "# HELP netanvil_spin_ratio Part of the workers' time spent polling for a due time (0-1). Spare time, not load.\n",
    );
    out.push_str("# TYPE netanvil_spin_ratio gauge\n");
    out.push_str(&format!("netanvil_spin_ratio{label} {:.4}\n", s.spin_ratio));

    out.push_str(
        "# HELP netanvil_rate_achievement Completed requests relative to those that were due (1.0 = all, even if late).\n",
    );
    out.push_str("# TYPE netanvil_rate_achievement gauge\n");
    out.push_str(&format!(
        "netanvil_rate_achievement{label} {:.4}\n",
        s.rate_achievement
    ));

    out.push_str(
        "# HELP netanvil_client_saturated Whether the client is the bottleneck (1=yes).\n",
    );
    out.push_str("# TYPE netanvil_client_saturated gauge\n");
    let saturated = matches!(
        s.assessment,
        netanvil_types::SaturationAssessment::ClientSaturated
            | netanvil_types::SaturationAssessment::BothSaturated
    );
    out.push_str(&format!(
        "netanvil_client_saturated{label} {}\n",
        if saturated { 1 } else { 0 }
    ));

    // CPU affinity ratio (only emit when there's data)
    if s.cpu_affinity_ratio > 0.0 {
        out.push_str("# HELP netanvil_cpu_affinity_ratio Fraction of sampled reads with correct CPU affinity.\n");
        out.push_str("# TYPE netanvil_cpu_affinity_ratio gauge\n");
        out.push_str(&format!(
            "netanvil_cpu_affinity_ratio{label} {:.4}\n",
            s.cpu_affinity_ratio
        ));
    }

    // TCP health metrics (from sampled TCP_INFO)
    if s.tcp_rtt_mean_ms > 0.0 {
        out.push_str("# HELP netanvil_tcp_rtt_mean_seconds Mean sampled TCP RTT.\n");
        out.push_str("# TYPE netanvil_tcp_rtt_mean_seconds gauge\n");
        out.push_str(&format!(
            "netanvil_tcp_rtt_mean_seconds{label} {:.6}\n",
            s.tcp_rtt_mean_ms / 1000.0
        ));

        out.push_str("# HELP netanvil_tcp_rtt_max_seconds Max sampled TCP RTT.\n");
        out.push_str("# TYPE netanvil_tcp_rtt_max_seconds gauge\n");
        out.push_str(&format!(
            "netanvil_tcp_rtt_max_seconds{label} {:.6}\n",
            s.tcp_rtt_max_ms / 1000.0
        ));

        out.push_str(
            "# HELP netanvil_tcp_retransmit_ratio TCP retransmit ratio from sampled TCP_INFO.\n",
        );
        out.push_str("# TYPE netanvil_tcp_retransmit_ratio gauge\n");
        out.push_str(&format!(
            "netanvil_tcp_retransmit_ratio{label} {:.6}\n",
            s.tcp_retransmit_ratio
        ));
    }

    // Protocol-level packet loss tracking
    if m.packets_sent > 0 {
        out.push_str("# HELP netanvil_packets_sent_total Protocol messages sent.\n");
        out.push_str("# TYPE netanvil_packets_sent_total counter\n");
        out.push_str(&format!(
            "netanvil_packets_sent_total{label} {}\n",
            m.packets_sent
        ));

        out.push_str("# HELP netanvil_packets_received_total Protocol responses received.\n");
        out.push_str("# TYPE netanvil_packets_received_total counter\n");
        out.push_str(&format!(
            "netanvil_packets_received_total{label} {}\n",
            m.packets_received
        ));

        out.push_str("# HELP netanvil_packets_lost_total Protocol messages declared lost.\n");
        out.push_str("# TYPE netanvil_packets_lost_total counter\n");
        out.push_str(&format!(
            "netanvil_packets_lost_total{label} {}\n",
            m.packets_lost
        ));

        out.push_str("# HELP netanvil_packets_given_up_total Protocol messages the client stopped waiting for before they counted as lost.\n");
        out.push_str("# TYPE netanvil_packets_given_up_total counter\n");
        out.push_str(&format!(
            "netanvil_packets_given_up_total{label} {}\n",
            m.packets_given_up
        ));

        out.push_str("# HELP netanvil_packets_surplus_total Protocol responses more than there were messages, a sign that others may hide lost ones.\n");
        out.push_str("# TYPE netanvil_packets_surplus_total counter\n");
        out.push_str(&format!(
            "netanvil_packets_surplus_total{label} {}\n",
            m.packets_surplus
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn targets_are_checked_for_the_running_protocol() {
        let accept = |protocol, target: &str| accept_targets(protocol, vec![target.into()]);

        let http = accept(Protocol::Http, "http://example.com/a").await;
        assert_eq!(http.unwrap().names(), ["http://example.com/a"]);
        let udp = accept(Protocol::Udp, "udp://localhost:80").await.unwrap();
        assert_eq!(udp.names(), ["udp://localhost:80"]);
        assert!(udp.addrs()[0].ip().is_loopback());

        assert!(accept(Protocol::Http, "tcp://127.0.0.1:80").await.is_err());
        assert!(accept(Protocol::Tcp, "127.0.0.1").await.is_err());
        assert!(accept_targets(Protocol::Http, vec![]).await.is_err());
    }
}
