use netanvil_core::{Report, TestResult};
use netanvil_distributed::result_store::StoredTestResult;
use netanvil_types::{ClientSignal, SaturationAssessment};

/// Output format for test results.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutputFormat {
    /// Human-readable table (default)
    Text,
    /// Machine-readable JSON to stdout
    Json,
}

impl OutputFormat {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "text" | "table" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "unknown output format: {other} (use 'text' or 'json')"
            )),
        }
    }
}

pub fn print_results(result: &TestResult, format: OutputFormat) {
    match format {
        OutputFormat::Text => {
            eprint!("{}", Report::new(result));
        }
        OutputFormat::Json => {
            // JSON goes to stdout (pipeable), not stderr
            let json = serde_json::to_string_pretty(result).expect("serialize TestResult");
            println!("{json}");
        }
    }
}

/// Print distributed test results. Text goes to stderr, JSON to stdout.
///
/// Used by both one-shot leader mode (via TestQueue) and the daemon's
/// result API. Both paths produce `StoredTestResult` from the same
/// `DistributedTestResult::from_distributed()` conversion.
pub fn print_stored_results(result: &StoredTestResult, format: OutputFormat) {
    match format {
        OutputFormat::Text => {
            eprintln!();
            eprintln!("─── Distributed Test Results ───");
            eprintln!("  Duration:       {:.1}s", result.duration_secs);
            eprintln!("  Total requests: {}", result.total_requests);
            eprintln!("  Total errors:   {}", result.total_errors);
            for (count, what) in [
                (result.rejected, "answered with an error"),
                (result.not_connected, "no connection"),
                (result.timeouts, "timed out"),
                (result.broken, "exchange failed"),
                (result.client_errors, "client-side failure"),
            ] {
                if let Some(count) = some(count) {
                    eprintln!("                    {count} {what}");
                }
            }
            if let Some(count) = some(result.generator_errors) {
                eprintln!(
                    "  Not generated:  {} (generate() failed, nothing sent)",
                    count
                );
            }
            if let Some(count) = some(result.in_flight_drops) {
                eprintln!(
                    "  Dropped:        {} (in-flight limit reached, not sent)",
                    count
                );
            }
            if let Some(count) = some(result.abandoned_requests) {
                eprintln!(
                    "  Abandoned:      {} (no answer when the drain timeout expired)",
                    count
                );
            }
            if let Some(loss) = result.packets.and_then(|p| p.describe_loss()) {
                eprintln!("  Packet loss:    {loss}");
            }
            eprintln!("  Avg RPS:        {:.1}", result.request_rate);
            if let Some(error_rate) = result.error_rate {
                eprintln!("  Error rate:     {:.4}%", error_rate * 100.0);
            }
            eprintln!("  Latency p50:    {}", latency(result.latency_p50_ms));
            eprintln!("  Latency p90:    {}", latency(result.latency_p90_ms));
            eprintln!("  Latency p99:    {}", latency(result.latency_p99_ms));
            eprintln!(
                "  Service time:   p50 {}, p90 {}, p99 {}",
                latency(result.service_time_p50_ms),
                latency(result.service_time_p90_ms),
                latency(result.service_time_p99_ms)
            );
            if let (Some(sent), Some(received)) =
                (result.throughput_send_mbps, result.throughput_recv_mbps)
            {
                eprintln!("  Throughput:     {sent:.1} Mbps sent, {received:.1} Mbps received");
            }
            eprintln!("  Saturation:     {}", saturation(result));
            for (header, counts) in &result.response_header_values {
                eprintln!("  Values of {header}:");
                for (value, count) in counts.most_common(10) {
                    eprintln!("    {count:>10} {value}");
                }
            }
            if let Some(count) = some(result.md5_mismatches) {
                eprintln!("  MD5 mismatches: {}", count);
            }
            if let Some(count) = some(result.event_log_drops) {
                eprintln!("  Event logs:     {} requests are missing", count);
            }
            eprintln!("  Nodes:          {}", result.nodes.len());
            for node in &result.nodes {
                eprintln!(
                    "    {}: {} reqs, {:.1} RPS, p99={}",
                    node.node_id,
                    node.total_requests,
                    node.current_rps,
                    latency(node.latency_p99_ms),
                );
                if let Some(error) = &node.error {
                    eprintln!("      {}: {error}", node.status);
                }
                for warning in &node.warnings {
                    eprintln!("      warning: {warning}");
                }
            }
            eprintln!("────────────────────────────────");
        }
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(result).expect("serialize StoredTestResult");
            println!("{json}");
        }
    }
}

/// The count, if there is something to tell.
fn some(count: Option<u64>) -> Option<u64> {
    count.filter(|&count| count > 0)
}

fn latency(ms: Option<f64>) -> String {
    ms.map_or("n/a".into(), |ms| format!("{ms:.2}ms"))
}

fn saturation(result: &StoredTestResult) -> String {
    let client = || ClientSignal::describe_all(&result.client_signals);
    match result.saturation {
        None => "unknown".into(),
        Some(SaturationAssessment::Healthy) => "none".into(),
        Some(SaturationAssessment::ClientSaturated) => format!("client ({})", client()),
        Some(SaturationAssessment::ServerSaturated) => "server".into(),
        Some(SaturationAssessment::BothSaturated) => format!("client ({}) and server", client()),
    }
}
