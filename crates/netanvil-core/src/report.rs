use std::fmt;
use std::time::Duration;

use crate::coordinator::ProgressUpdate;
use crate::result::TestResult;
use netanvil_types::{
    ClientSignal, SaturationAssessment, SaturationInfo, ServerSignal, WorkerDrops,
};

/// A formatted report of test results.
///
/// Wraps `TestResult` with a `Display` implementation that produces
/// a human-readable summary. Keeps data (TestResult) separate from
/// presentation.
pub struct Report<'a> {
    pub result: &'a TestResult,
}

impl<'a> Report<'a> {
    pub fn new(result: &'a TestResult) -> Self {
        Self { result }
    }
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = self.result;

        writeln!(f)?;
        writeln!(f, "\u{2501}\u{2501}\u{2501} Results \u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}")?;
        writeln!(f, "  Duration:        {:>10.2?}", r.duration)?;
        writeln!(f, "  Total requests:  {:>10}", r.total_requests)?;
        writeln!(f, "  Total errors:    {:>10}", r.total_errors)?;
        for (count, what) in [
            (r.rejected, "answered with an error"),
            (r.not_connected, "no connection"),
            (r.timeouts, "timed out"),
            (r.broken, "exchange failed"),
            (r.client_errors, "client-side failure"),
        ] {
            if count > 0 {
                writeln!(f, "    {count:>23}  {what}")?;
            }
        }
        if r.generator_errors > 0 {
            writeln!(
                f,
                "  Not generated:   {:>10}  (generate() failed, nothing sent)",
                r.generator_errors
            )?;
        }
        writeln!(f, "  Request rate:    {:>10.1} req/s", r.request_rate)?;
        let error_rate = match r.error_rate {
            Some(rate) => format!("{:>10.2}% of the requests with an outcome", rate * 100.0),
            None => format!("{:>11}", "n/a"),
        };
        writeln!(f, "  Error rate:      {error_rate}")?;
        writeln!(f)?;
        // The same that count as slower than all others in pass/fail criteria.
        let not_included = |f: &mut std::fmt::Formatter<'_>| match r.unanswered {
            0 => Ok(()),
            n => writeln!(
                f,
                "    not included:  {n:>10} (waited in vain, slower than those above)"
            ),
        };
        writeln!(f, "  Latency of successful requests:")?;
        writeln!(
            f,
            "    p50:           {:>10}",
            format_latency(r.latency_p50)
        )?;
        writeln!(
            f,
            "    p90:           {:>10}",
            format_latency(r.latency_p90)
        )?;
        writeln!(
            f,
            "    p99:           {:>10}",
            format_latency(r.latency_p99)
        )?;
        writeln!(
            f,
            "    max:           {:>10}",
            format_latency(r.latency_max)
        )?;
        if r.latency_overflow_count > 0 {
            writeln!(
                f,
                "    off scale:     {:>10} (longer than max)",
                r.latency_overflow_count
            )?;
        }
        not_included(f)?;
        writeln!(f)?;
        writeln!(f, "  Service time (without client-side delay):")?;
        writeln!(
            f,
            "    p50:           {:>10}",
            format_latency(r.service_time_p50)
        )?;
        writeln!(
            f,
            "    p90:           {:>10}",
            format_latency(r.service_time_p90)
        )?;
        writeln!(
            f,
            "    p99:           {:>10}",
            format_latency(r.service_time_p99)
        )?;
        writeln!(
            f,
            "    max:           {:>10}",
            format_latency(r.service_time_max)
        )?;
        not_included(f)?;

        let s = &r.saturation;
        let many_waited = s.connection_wait_ratio > 0.01 && s.connection_wait_max_ns > 1_000_000;
        if s.connection_wait_mean_ns > 1_000_000 || many_waited {
            writeln!(f)?;
            writeln!(f, "  Wait for a connection (part of the latency):")?;
            writeln!(
                f,
                "    Per request:   {:>10} mean, {} max",
                format_ns(s.connection_wait_mean_ns),
                format_ns(s.connection_wait_max_ns)
            )?;
            writeln!(
                f,
                "    Mostly waiting:{:>10.1}% of requests",
                s.connection_wait_ratio * 100.0
            )?;
            if let (Some(usual), Some(mean)) = (s.service_time_usual_ns, s.service_time_mean_ns) {
                writeln!(
                    f,
                    "    Service time:  {:>10} usual, {} mean",
                    format_ns(usual),
                    format_ns(mean)
                )?;
            }
        }

        let in_flight_drops = r.saturation.in_flight_drops;
        if in_flight_drops > 0 || r.abandoned_requests > 0 {
            writeln!(f)?;
            writeln!(f, "  Requests without a result:")?;
            if in_flight_drops > 0 {
                writeln!(
                    f,
                    "    Not sent:      {in_flight_drops:>10} (in-flight limit reached)"
                )?;
            }
            if r.abandoned_requests > 0 {
                writeln!(
                    f,
                    "    Abandoned:     {:>10} (unfinished at end of test)",
                    r.abandoned_requests
                )?;
            }
        }

        for (header, counts) in &r.response_header_values {
            writeln!(f)?;
            writeln!(f, "  Values of {header}:")?;
            for (value, count) in counts.most_common(10) {
                writeln!(f, "    {count:>23}  {value}")?;
            }
        }
        if r.md5_mismatches > 0 {
            writeln!(f)?;
            writeln!(f, "  MD5 mismatches:  {:>10}", r.md5_mismatches)?;
        }
        if r.event_log_drops > 0 {
            writeln!(f)?;
            writeln!(
                f,
                "  Event log:       {:>10} requests are missing",
                r.event_log_drops
            )?;
        }

        if let Some(loss) = r.packets().describe_loss() {
            writeln!(f)?;
            // The first number is aligned with those above.
            let indent = 10_usize.saturating_sub(loss.find('%').unwrap_or(0));
            writeln!(f, "  Packet loss:     {:indent$}{loss}", "")?;
        }

        if let Some(fast_open) = r.tcp_fast_open {
            writeln!(f)?;
            writeln!(
                f,
                "  TCP Fast Open:   {:>10} {}",
                fast_open.accepted,
                fast_open.describe()
            )?;
        }

        // Show throughput if any bytes were transferred
        if r.total_bytes_sent > 0 || r.total_bytes_received > 0 {
            writeln!(f)?;
            writeln!(f, "  Throughput:")?;
            if r.total_bytes_sent > 0 {
                writeln!(
                    f,
                    "    Send:          {:>10.1} Mbps ({:.1} MB)",
                    r.throughput_send_mbps,
                    r.total_bytes_sent as f64 / 1_000_000.0
                )?;
            }
            if r.total_bytes_received > 0 {
                writeln!(
                    f,
                    "    Receive:       {:>10.1} Mbps ({:.1} MB)",
                    r.throughput_recv_mbps,
                    r.total_bytes_received as f64 / 1_000_000.0
                )?;
            }
        }

        // Show saturation info if any signals were detected
        let s = &r.saturation;
        if s.backpressure_drops > 0
            || s.scheduling_delay_mean_ns > 1_000_000
            || s.delayed_request_ratio > 0.01
        {
            writeln!(f)?;
            writeln!(f, "  Client saturation:")?;
            if s.backpressure_drops > 0 {
                writeln!(
                    f,
                    "    Backpressure:  {:>10} dropped ({:.1}%)",
                    s.backpressure_drops,
                    s.backpressure_ratio * 100.0
                )?;
            }
            if let Some(workers) = s.describe_workers_behind() {
                writeln!(f, "    Behind others: {workers}")?;
            }
            writeln!(
                f,
                "    Timer delay:   {:>10} mean, {} max",
                format_ns(s.timer_delay_mean_ns),
                format_ns(s.timer_delay_max_ns)
            )?;
            writeln!(
                f,
                "    Worker delay:  {:>10} mean, {} max",
                format_ns(s.worker_delay_mean_ns),
                format_ns(s.worker_delay_max_ns)
            )?;
            writeln!(
                f,
                "    Task delay:    {:>10} mean, {} max",
                format_ns(s.task_delay_mean_ns),
                format_ns(s.task_delay_max_ns)
            )?;
            writeln!(
                f,
                "    Total delay:   {:>10} mean, {} max",
                format_ns(s.scheduling_delay_mean_ns),
                format_ns(s.scheduling_delay_max_ns)
            )?;
            writeln!(
                f,
                "    Delayed (>1ms):{:>10.1}% of requests",
                s.delayed_request_ratio * 100.0
            )?;
        }

        if let Some(assessment) = describe_assessment(s) {
            writeln!(f)?;
            writeln!(f, "  Assessment:      {assessment}")?;
        }
        for warning in &r.warnings {
            writeln!(f)?;
            writeln!(f, "  Warning: {warning}")?;
        }

        write!(f, "\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}")
    }
}

fn format_latency(latency: Option<Duration>) -> String {
    latency.map_or("n/a".into(), |latency| format!("{latency:.2?}"))
}

/// Formats a single line of live progress for display during a test.
pub struct ProgressLine<'a> {
    pub update: &'a ProgressUpdate,
}

impl<'a> ProgressLine<'a> {
    pub fn new(update: &'a ProgressUpdate) -> Self {
        Self { update }
    }
}

impl fmt::Display for ProgressLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let u = self.update;
        let remaining = format_duration_short(u.remaining);

        // If significant bytes are flowing, show throughput alongside RPS
        let (send_mbps, recv_mbps) = u.throughput_mbps();
        let has_throughput = send_mbps > 0.1 || recv_mbps > 0.1;

        if has_throughput {
            write!(
                f,
                "[{remaining:>6} remaining]  {rps:>8.1} ops/s  |  {send:>7.1} Mbps send  |  total {total:>8}  errors {errors}",
                rps = u.current_rps,
                send = send_mbps,
                total = u.counts.requests,
                errors = u.counts.errors,
            )?;
        } else {
            let p99_ms = u.window.latency_p99_ns.map(|ns| ns as f64 / 1e6);
            let p99 = p99_ms.map_or("n/a".into(), |ms| format!("{ms:.1}ms"));
            write!(
                f,
                "[{remaining:>6} remaining]  {rps:>8.1} req/s  |  p99 {p99:>9}  |  total {total:>8}  errors {errors}",
                rps = u.current_rps,
                total = u.counts.requests,
                errors = u.counts.errors,
            )?;
        }

        // Show saturation warning inline when detected
        for label in short_labels(&u.saturation) {
            write!(f, "  [{label}]")?;
        }
        // Even if the drops do not matter for the test as a whole.
        let worst = &u.saturation.worst_workers;
        let worst = &worst[..worst.len().min(1)];
        let behind = u.saturation.workers_behind.unwrap_or(0);
        if let Some(worst) = WorkerDrops::describe_worst(worst, behind) {
            write!(f, "  [{worst}]")?;
        }
        Ok(())
    }
}

/// For the progress line: who is saturated, and whether requests wait.
fn short_labels(s: &SaturationInfo) -> Vec<&'static str> {
    let saturated = match s.assessment {
        SaturationAssessment::ClientSaturated => Some("CLIENT SATURATED"),
        SaturationAssessment::ServerSaturated if s.only_in_flight_limit() => {
            Some("IN-FLIGHT LIMIT")
        }
        SaturationAssessment::ServerSaturated => Some("SERVER SATURATED"),
        SaturationAssessment::BothSaturated => Some("CLIENT+SERVER SATURATED"),
        SaturationAssessment::WaitedForConnections | SaturationAssessment::Healthy => None,
    };
    let waits = s
        .has_too_few_connections()
        .then_some("WAITS FOR CONNECTIONS");
    saturated.into_iter().chain(waits).collect()
}

/// `None` if there is nothing to complain about.
fn describe_assessment(s: &SaturationInfo) -> Option<String> {
    let client = s.assessment.is_client_saturated().then(|| {
        let reasons = ClientSignal::describe_all(&s.client_signals, s.only_some_workers_behind);
        format!("CLIENT SATURATED — {reasons}")
    });
    let server = s.assessment.is_server_saturated().then(|| {
        if s.only_in_flight_limit() {
            "IN-FLIGHT LIMIT REACHED — requests were not sent because too many others \
             were unanswered; if the server is just slow, raise --max-in-flight"
                .to_string()
        } else {
            let signals: Vec<_> = s.server_signals.iter().map(describe_signal).collect();
            format!("SERVER SATURATED — {}", signals.join(", "))
        }
    });
    // Says nothing about who is saturated.
    let waits = s.has_too_few_connections().then(|| {
        let reason = ClientSignal::TooFewConnections.describe();
        format!("WAITS FOR CONNECTIONS — {reason}")
    });
    let lines: Vec<_> = [client, server, waits].into_iter().flatten().collect();
    (!lines.is_empty()).then(|| lines.join(&format!("\n{:19}", "")))
}

fn describe_signal(signal: &ServerSignal) -> &'static str {
    match signal {
        ServerSignal::Errors => "it fails requests",
        ServerSignal::SlowResponses => "it answers slowly",
        ServerSignal::InFlightLimit => "the in-flight limit was reached",
        ServerSignal::NoResponses => "it stopped answering",
        // Slow requests and a short drain timeout have the same effect.
        ServerSignal::Unfinished => "many requests were unfinished at the end of the test",
    }
}

fn format_ns(ns: u64) -> String {
    if ns >= 1_000_000_000 {
        format!("{:.2}s", ns as f64 / 1_000_000_000.0)
    } else if ns >= 1_000_000 {
        format!("{:.2}ms", ns as f64 / 1_000_000.0)
    } else if ns >= 1_000 {
        format!("{:.2}\u{03bc}s", ns as f64 / 1_000.0)
    } else {
        format!("{}ns", ns)
    }
}

fn format_duration_short(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Saturated" always comes with its own reason, never with that of the waits.
    #[test]
    fn waits_for_connections_have_a_line_of_their_own() {
        let info = |client: &[ClientSignal], server: &[ServerSignal]| SaturationInfo {
            assessment: SaturationAssessment::from_signals(client, server),
            client_signals: client.into(),
            server_signals: server.into(),
            ..Default::default()
        };
        let (waits, late) = (ClientSignal::TooFewConnections, ClientSignal::LateStarts);
        let errors = [ServerSignal::Errors];
        let waited = (
            "WAITS FOR CONNECTIONS",
            "WAITS FOR CONNECTIONS — there were too few",
        );
        let client = (
            "CLIENT SATURATED",
            "CLIENT SATURATED — add more cores or nodes",
        );
        let server = ("SERVER SATURATED", "SERVER SATURATED — it fails requests");
        let both = "CLIENT+SERVER SATURATED";
        for (info, labels, lines) in [
            (info(&[], &[]), vec![], vec![]),
            (info(&[waits], &[]), vec![waited.0], vec![waited.1]),
            (info(&[late], &[]), vec![client.0], vec![client.1]),
            (
                info(&[late, waits], &[]),
                vec![client.0, waited.0],
                vec![client.1, waited.1],
            ),
            (
                info(&[waits], &errors),
                vec![server.0, waited.0],
                vec![server.1, waited.1],
            ),
            (
                info(&[late, waits], &errors),
                vec![both, waited.0],
                vec![client.1, server.1, waited.1],
            ),
        ] {
            assert_eq!(short_labels(&info), labels);
            let text = describe_assessment(&info).unwrap_or_default();
            let found: Vec<_> = text.lines().map(str::trim).collect();
            assert_eq!(found.len(), lines.len(), "{text}");
            for (found, start) in found.iter().zip(lines) {
                assert!(found.starts_with(start), "{text}");
            }
        }
    }
}
