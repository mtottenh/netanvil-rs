//! What people read about a test: the line that shows how it is going, and the report at
//! its end.

use std::fmt;
use std::time::Duration;

use netanvil_core::ProgressUpdate;
use netanvil_proto::result::{AgentSection, Figures, SaturationSection, Totals};
use netanvil_proto::ResultDocument;
use netanvil_types::text::printable;
use netanvil_types::{
    ClientSignal, FailureKind, SaturationAssessment, SaturationInfo, ServerSignal, WorkerDrops,
};

/// The report on a test, whether it ran on this machine or on agents. The verdict is not
/// part of it.
pub struct Report<'a>(pub &'a ResultDocument);

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Without `..`, so that what is new is shown, or is said not to be.
        let ResultDocument {
            figures,
            agents,

            // `output` has these below the report. The verdict has the notes.
            error: _,
            verdict: _,
            notes: _,
            // For programs.
            format_version: _,
        } = self.0;
        let &Figures {
            duration_secs,
            ref totals,
            request_rate_rps,
            throughput_send_mbps,
            throughput_recv_mbps,
            latency_p50_ms,
            latency_p90_ms,
            latency_p99_ms,
            latency_max_ms,
            latency_overflow_count,
            service_time_p50_ms,
            service_time_p90_ms,
            service_time_p99_ms,
            service_time_max_ms,
            ref response_header_values,
            ref saturation,
            ref warnings,

            // `error` says it, and the log.
            stuck_threads: _,
        } = figures;
        let &Totals {
            total_requests,
            total_errors,
            error_ratio,
            generator_errors,
            in_flight_drops,
            abandoned_requests,
            unanswered,
            bytes_sent,
            bytes_received,
            packets,
            tcp_fast_open,
            md5_mismatches,
            event_log_drops,

            // Below, by kind.
            rejected: _,
            not_connected: _,
            timeouts: _,
            broken: _,
            client_errors: _,
            // In `first_error`.
            first_errors: _,
            // In `client_saturation`.
            backpressure_drops: _,
        } = totals;

        writeln!(f)?;
        writeln!(f, "━━━ Results {}", "━".repeat(37))?;
        let duration = Duration::from_secs_f64(duration_secs.unwrap_or(0.0).max(0.0));
        writeln!(f, "  Duration:        {duration:>10.2?}")?;
        writeln!(f, "  Total requests:  {:>10}", total_requests)?;
        writeln!(f, "  Total errors:    {:>10}", total_errors)?;
        for kind in FailureKind::of_errors() {
            if let Some(count) = some(totals.failed(kind)) {
                writeln!(f, "    {count:>23}  {}", kind.describe())?;
                self.first_error(f, kind)?;
            }
        }
        if let Some(count) = some(generator_errors) {
            writeln!(
                f,
                "  Not generated:   {count:>10}  (generate() failed, nothing sent)"
            )?;
            self.first_error(f, FailureKind::GeneratorError)?;
        }
        writeln!(f, "  Request rate:    {:>10.1} req/s", request_rate_rps)?;
        let error_rate = match error_ratio {
            Some(ratio) => format!("{:>10.2}% of the requests with an outcome", ratio * 100.0),
            None => format!("{:>11}", "n/a"),
        };
        writeln!(f, "  Error rate:      {error_rate}")?;

        for (title, [p50, p90, p99, max], off_scale) in [
            (
                "Latency of successful requests:",
                [
                    latency_p50_ms,
                    latency_p90_ms,
                    latency_p99_ms,
                    latency_max_ms,
                ],
                latency_overflow_count,
            ),
            (
                "Service time (without client-side delay):",
                [
                    service_time_p50_ms,
                    service_time_p90_ms,
                    service_time_p99_ms,
                    service_time_max_ms,
                ],
                None,
            ),
        ] {
            writeln!(f)?;
            writeln!(f, "  {title}")?;
            writeln!(f, "    p50:           {:>10}", latency(p50))?;
            writeln!(f, "    p90:           {:>10}", latency(p90))?;
            writeln!(f, "    p99:           {:>10}", latency(p99))?;
            writeln!(f, "    max:           {:>10}", latency(max))?;
            if let Some(count) = some(off_scale) {
                writeln!(f, "    off scale:     {count:>10} (longer than max)")?;
            }
            // The same that count as slower than all others in pass/fail criteria.
            if let Some(count) = some(unanswered) {
                writeln!(
                    f,
                    "    not included:  {count:>10} (waited in vain, slower than those above)"
                )?;
            }
        }

        self.connection_wait(f)?;

        let not_sent = some(in_flight_drops);
        let abandoned = some(abandoned_requests);
        if not_sent.or(abandoned).is_some() {
            writeln!(f)?;
            writeln!(f, "  Requests without a result:")?;
            if let Some(count) = not_sent {
                writeln!(
                    f,
                    "    Not sent:      {count:>10} (in-flight limit reached)"
                )?;
            }
            if let Some(count) = abandoned {
                writeln!(
                    f,
                    "    Abandoned:     {count:>10} (unfinished at end of test)"
                )?;
            }
        }

        for (header, counts) in response_header_values {
            writeln!(f)?;
            writeln!(f, "  Values of {}:", printable(header))?;
            for (value, count) in counts.most_common(10) {
                writeln!(f, "    {count:>23}  {value}")?;
            }
        }
        if let Some(count) = some(md5_mismatches) {
            writeln!(f)?;
            writeln!(f, "  MD5 mismatches:  {count:>10}")?;
        }
        if let Some(count) = some(event_log_drops) {
            writeln!(f)?;
            writeln!(f, "  Event log:       {count:>10} requests are missing")?;
        }
        if let Some(loss) = packets.and_then(|p| p.counters().describe_loss()) {
            writeln!(f)?;
            // The first number is aligned with those above.
            let indent = 10_usize.saturating_sub(loss.find('%').unwrap_or(0));
            writeln!(f, "  Packet loss:     {:indent$}{loss}", "")?;
        }
        if let Some(fast_open) = tcp_fast_open {
            writeln!(f)?;
            writeln!(
                f,
                "  TCP Fast Open:   {:>10} {}",
                fast_open.accepted,
                fast_open.describe()
            )?;
        }

        let sent = some(bytes_sent).zip(throughput_send_mbps);
        let received = some(bytes_received).zip(throughput_recv_mbps);
        if sent.or(received).is_some() {
            writeln!(f)?;
            writeln!(f, "  Throughput:")?;
            for (what, traffic) in [("Send:   ", sent), ("Receive:", received)] {
                if let Some((bytes, mbps)) = traffic {
                    let megabytes = bytes as f64 / 1e6;
                    writeln!(f, "    {what}       {mbps:>10.1} Mbps ({megabytes:.1} MB)")?;
                }
            }
        }

        self.client_saturation(f)?;
        if let Some(assessment) = describe_assessment(saturation) {
            writeln!(f)?;
            writeln!(f, "  Assessment:      {assessment}")?;
        }
        for warning in warnings {
            writeln!(f)?;
            writeln!(f, "  Warning: {}", printable(warning))?;
        }
        if let Some(agents) = agents {
            writeln!(f)?;
            writeln!(f, "  Agents:")?;
            agents
                .iter()
                .try_for_each(|agent| describe_agent(f, agent))?;
        }
        write!(f, "{}", "━".repeat(49))
    }
}

impl Report<'_> {
    fn first_error(&self, f: &mut fmt::Formatter<'_>, kind: FailureKind) -> fmt::Result {
        let mut first = self.0.figures.totals.first_errors.iter().flatten();
        match first.find(|error| error.outcome == kind) {
            Some(error) => writeln!(f, "    {:>23}  first: {}", "", printable(&error.message)),
            None => Ok(()),
        }
    }

    /// Only if it matters.
    fn connection_wait(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = &self.0.figures.saturation;
        let more_than = |value: Option<f64>, limit| value.is_some_and(|value| value > limit);
        let many_waited =
            more_than(s.connection_wait_ratio, 0.01) && more_than(s.connection_wait_max_ms, 1.0);
        if !more_than(s.connection_wait_mean_ms, 1.0) && !many_waited {
            return Ok(());
        }
        writeln!(f)?;
        writeln!(f, "  Wait for a connection (part of the latency):")?;
        writeln!(
            f,
            "    Per request:   {:>10} mean, {} max",
            latency(s.connection_wait_mean_ms),
            latency(s.connection_wait_max_ms)
        )?;
        if let Some(ratio) = s.connection_wait_ratio {
            writeln!(f, "    Mostly waiting:{:>10.1}% of requests", ratio * 100.0)?;
        }
        if s.service_time_usual_ms
            .and(s.service_time_mean_ms)
            .is_some()
        {
            writeln!(
                f,
                "    Service time:  {:>10} usual, {} mean",
                latency(s.service_time_usual_ms),
                latency(s.service_time_mean_ms)
            )?;
        }
        Ok(())
    }

    /// Only if there is something to tell.
    fn client_saturation(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = &self.0.figures;
        let s = &r.saturation;
        let &SaturationSection {
            backpressure_ratio,
            timer_delay_mean_ms,
            timer_delay_max_ms,
            worker_delay_mean_ms,
            worker_delay_max_ms,
            task_delay_mean_ms,
            task_delay_max_ms,
            scheduling_delay_mean_ms,
            scheduling_delay_max_ms,
            delayed_request_ratio,

            // In `describe_workers_behind`.
            workers_behind: _,
            worst_workers: _,
            // In `describe_assessment`.
            assessment: _,
            client_signals: _,
            server_signals: _,
            only_some_workers_behind: _,
            // In `connection_wait`.
            connection_wait_mean_ms: _,
            connection_wait_max_ms: _,
            connection_wait_ratio: _,
            service_time_usual_ms: _,
            service_time_mean_ms: _,
            // Only for programs.
            handout_lead_mean_ms: _,
            spin_ratio: _,
            rate_achievement_ratio: _,
            cpu_affinity_ratio: _,
            tcp_rtt_mean_ms: _,
            tcp_rtt_max_ms: _,
            tcp_retransmit_ratio: _,
        } = s;
        let dropped = some(r.totals.backpressure_drops);
        let is_late = scheduling_delay_mean_ms.is_some_and(|ms| ms > 1.0)
            || delayed_request_ratio.is_some_and(|ratio| ratio > 0.01);
        if dropped.is_none() && !is_late {
            return Ok(());
        }
        writeln!(f)?;
        writeln!(f, "  Client saturation:")?;
        if let Some(count) = dropped {
            let percent = backpressure_ratio.unwrap_or(0.0) * 100.0;
            writeln!(f, "    Backpressure:  {count:>10} dropped ({percent:.1}%)")?;
        }
        if let Some(workers) = describe_workers_behind(s) {
            writeln!(f, "    Behind others: {workers}")?;
        }
        for (name, mean, max) in [
            ("Timer delay: ", timer_delay_mean_ms, timer_delay_max_ms),
            ("Worker delay:", worker_delay_mean_ms, worker_delay_max_ms),
            ("Task delay:  ", task_delay_mean_ms, task_delay_max_ms),
            (
                "Total delay: ",
                scheduling_delay_mean_ms,
                scheduling_delay_max_ms,
            ),
        ] {
            let (mean, max) = (latency(mean), latency(max));
            writeln!(f, "    {name}  {mean:>10} mean, {max} max")?;
        }
        if let Some(ratio) = delayed_request_ratio {
            writeln!(f, "    Delayed (>1ms):{:>10.1}% of requests", ratio * 100.0)?;
        }
        Ok(())
    }
}

fn describe_agent(f: &mut fmt::Formatter<'_>, agent: &AgentSection) -> fmt::Result {
    let AgentSection {
        id,
        status,
        error,
        figures: r,

        // Only for programs.
        addr: _,
        certificate: _,
        target_rps: _,
        workers: _,
    } = agent;
    writeln!(
        f,
        "    {}: {} requests, {:.1} req/s, {} errors, p99 {}",
        printable(id),
        r.totals.total_requests,
        r.request_rate_rps,
        r.totals.total_errors,
        latency(r.latency_p99_ms),
    )?;
    if let Some(error) = error {
        writeln!(f, "      {status}: {}", printable(error))?;
    }
    if let Some(workers) = describe_workers_behind(&r.saturation) {
        writeln!(f, "      behind others: {workers}")?;
    }
    for warning in &r.warnings {
        writeln!(f, "      warning: {}", printable(warning))?;
    }
    Ok(())
}

/// How a test is going, in one line.
pub struct ProgressLine<'a>(pub &'a ProgressUpdate);

impl fmt::Display for ProgressLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let u = self.0;
        let remaining = u.remaining.as_secs();
        let remaining = match remaining >= 60 {
            true => format!("{}m{:02}s", remaining / 60, remaining % 60),
            false => format!("{remaining}s"),
        };
        let (rps, total, errors) = (u.current_rps, u.counts.requests, u.counts.errors);
        write!(f, "[{remaining:>6} remaining]  ")?;
        // If there is much traffic, it says more than the latency.
        let (send, receive) = u.throughput_mbps();
        if send > 0.1 || receive > 0.1 {
            write!(f, "{rps:>8.1} ops/s  |  {send:>7.1} Mbps send")?;
        } else {
            let p99 = u.window.latency_p99_ns.map(|ns| ns as f64 / 1e6);
            let p99 = p99.map_or("n/a".into(), |ms| format!("{ms:.1}ms"));
            write!(f, "{rps:>8.1} req/s  |  p99 {p99:>9}")?;
        }
        write!(f, "  |  total {total:>8}  errors {errors}")?;

        for label in short_labels(&u.saturation) {
            write!(f, "  [{label}]")?;
        }
        // Even if the drops do not matter for the test as a whole.
        let worst = &u.saturation.worst_workers;
        let worst = &worst[..worst.len().min(1)];
        let behind = u.saturation.workers_behind.unwrap_or(0);
        match WorkerDrops::describe_worst(worst, behind) {
            Some(worst) => write!(f, "  [{worst}]"),
            None => Ok(()),
        }
    }
}

/// For the progress line: who is saturated, and whether requests wait.
fn short_labels(s: &SaturationInfo) -> impl Iterator<Item = &'static str> {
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
    saturated.into_iter().chain(waits)
}

/// `None` if there is nothing to complain about, or nothing is known.
fn describe_assessment(s: &SaturationSection) -> Option<String> {
    let assessment = s.assessment?;
    let client = assessment.is_client_saturated().then(|| {
        let only_some_workers = s.only_some_workers_behind.unwrap_or(false);
        let reasons = ClientSignal::describe_all(&s.client_signals, only_some_workers);
        format!("CLIENT SATURATED — {reasons}")
    });
    let signals = s.server_signals.as_deref().unwrap_or(&[]);
    let server = assessment.is_server_saturated().then(|| {
        if signals == [ServerSignal::InFlightLimit] {
            "IN-FLIGHT LIMIT REACHED — requests were not sent because too many others \
             were unanswered; if the server is just slow, raise --max-in-flight"
                .to_string()
        } else if signals.is_empty() {
            "SERVER SATURATED".into()
        } else {
            let signals: Vec<_> = signals.iter().map(describe_signal).collect();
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

fn describe_workers_behind(s: &SaturationSection) -> Option<String> {
    let worst = s.worst_workers.as_deref()?;
    WorkerDrops::describe_worst(worst, s.workers_behind.unwrap_or(0))
}

/// The count, if there is something to tell.
fn some(count: Option<u64>) -> Option<u64> {
    count.filter(|&count| count > 0)
}

fn latency(ms: Option<f64>) -> String {
    let nanos = ms.map(|ms| (ms * 1e6).round() as u64);
    nanos.map_or("n/a".into(), |ns| {
        format!("{:.2?}", Duration::from_nanos(ns))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_api::document;
    use netanvil_core::TestResult;
    use netanvil_types::{Counts, FastOpenCounts, FirstErrors};

    fn report(result: &TestResult) -> String {
        Report(&document(result, None, None)).to_string()
    }

    /// A result with these counters.
    fn with(counts: Counts, abandoned_requests: u64) -> TestResult {
        TestResult {
            duration: Duration::from_secs(10),
            counts,
            abandoned_requests,
            ..Default::default()
        }
    }

    #[test]
    fn a_report_says_what_became_of_the_requests() {
        let counts = Counts {
            requests: 100,
            errors: 40,
            rejected: 10,
            client_errors: 30,
            unanswered: 25,
            in_flight_drops: 3,
            generator_errors: 6,
            event_log_drops: 7,
            bytes_sent: 5_000_000,
            ..Default::default()
        };
        let mut result = with(counts, 42);
        let first = &mut result.first_errors;
        first.add(FailureKind::Rejected, 1.0, "answered with status 503");
        first.add(FailureKind::GeneratorError, 1.0, "line 3: nil");
        let text = report(&result);
        for expected in [
            "  Duration:            10.00s\n",
            "  Total errors:            40\n",
            "    10  answered with an error\n                             first: answered with \
             status 503\n                         30  client-side failure\n  Not",
            "Not generated:            6  (generate() failed, nothing sent)\n",
            "first: line 3: nil\n",
            "  Request rate:          10.0 req/s\n",
            "  Error rate:           40.00% of the requests with an outcome\n",
            "    p50:                  n/a\n",
            "    Not sent:               3 (in-flight limit reached)\n",
            "    Abandoned:             42 (unfinished at end of test)\n",
            "  Event log:                7 requests are missing\n",
            "    Send:                 4.0 Mbps (5.0 MB)\n",
        ] {
            assert!(text.contains(expected), "{expected:?} is not in {text}");
        }
        // Neither do the service times.
        let not_included = "    not included:          70 (waited in vain";
        assert_eq!(text.matches(not_included).count(), 2, "{text}");
        for unknown in ["Receive", "MD5", "Packet", "Agents", "Client saturation"] {
            assert!(!text.contains(unknown), "{unknown} is in {text}");
        }
        assert!(!report(&with(Counts::default(), 0)).contains("not included"));
    }

    #[test]
    fn a_note_about_the_rate_is_said_once() {
        let mut result = with(Counts::default(), 0);
        result.rate_warnings = vec!["the signal was missing".into()];
        assert_eq!(document(&result, None, None).notes, result.rate_warnings);
        let judged = document(&result, None, Some(result.judge(&[])));
        assert!(judged.notes.is_empty(), "{:?}", judged.notes);
        assert_eq!(judged.verdict.unwrap().notes, result.rate_warnings);
    }

    fn saturated(signals: &[ServerSignal]) -> TestResult {
        TestResult {
            saturation: SaturationInfo {
                assessment: SaturationAssessment::ServerSaturated,
                server_signals: signals.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn the_server_is_not_blamed_for_the_in_flight_limit_alone() {
        let text = report(&saturated(&[ServerSignal::InFlightLimit]));
        assert!(text.contains("--max-in-flight"), "{text}");
        assert!(!text.contains("SERVER SATURATED"), "{text}");
        // Not the only sign: raising the limit would not help.
        let both = [ServerSignal::InFlightLimit, ServerSignal::Unfinished];
        let text = report(&saturated(&both));
        assert!(!text.contains("--max-in-flight"), "{text}");
        assert!(text.contains("SERVER SATURATED"), "{text}");
        assert!(text.contains("unfinished at the end"), "{text}");
    }

    fn signs(client: &[ClientSignal], server: &[ServerSignal]) -> SaturationInfo {
        SaturationInfo {
            assessment: SaturationAssessment::from_signals(client, server),
            client_signals: client.into(),
            server_signals: server.into(),
            ..Default::default()
        }
    }

    /// "Saturated" always comes with its own reason, never with that of the waits.
    #[test]
    fn waits_for_connections_have_a_line_of_their_own() {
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
            (signs(&[], &[]), vec![], vec![]),
            (signs(&[waits], &[]), vec![waited.0], vec![waited.1]),
            (signs(&[late], &[]), vec![client.0], vec![client.1]),
            (
                signs(&[late, waits], &[]),
                vec![client.0, waited.0],
                vec![client.1, waited.1],
            ),
            (
                signs(&[waits], &errors),
                vec![server.0, waited.0],
                vec![server.1, waited.1],
            ),
            (
                signs(&[late, waits], &errors),
                vec![both, waited.0],
                vec![client.1, server.1, waited.1],
            ),
        ] {
            assert_eq!(short_labels(&info).collect::<Vec<_>>(), labels);
            let text = describe_assessment(&SaturationSection::of(&info)).unwrap_or_default();
            let found: Vec<_> = text.lines().map(str::trim).collect();
            assert_eq!(found.len(), lines.len(), "{text}");
            for (found, start) in found.iter().zip(lines) {
                assert!(found.starts_with(start), "{text}");
            }
        }
        // One agent waits, another is too busy.
        let text = of_agents(vec![
            agent("a", signs(&[waits], &[])),
            agent("b", signs(&[late], &[])),
        ]);
        assert!(text.contains(client.1), "{text}");
        assert!(text.contains(waited.1), "{text}");
        assert!(!text.contains("SERVER"), "{text}");
    }

    #[test]
    fn a_report_says_how_long_requests_waited_for_a_connection() {
        let waited = |mean_us: u64, max_us: u64, ratio| SaturationInfo {
            connection_wait_mean_ns: mean_us * 1000,
            connection_wait_max_ns: max_us * 1000,
            connection_wait_ratio: ratio,
            service_time_usual_ns: Some(5_000_000),
            service_time_mean_ns: Some(21_000_000),
            ..Default::default()
        };
        let text = |saturation| {
            report(&TestResult {
                saturation,
                ..Default::default()
            })
        };
        let title = "  Wait for a connection (part of the latency):\n";
        let expected = "    Per request:      40.00ms mean, 900.00ms max\n    \
                        Mostly waiting:      25.0% of requests\n    \
                        Service time:      5.00ms usual, 21.00ms mean\n";
        let long = text(waited(40_000, 900_000, 0.25));
        assert!(long.contains(&format!("{title}{expected}")), "{long}");
        // Few requests may still have waited for long.
        assert!(text(waited(900, 1100, 0.02)).contains(title));
        for (mean_us, max_us, ratio) in [(900, 900, 0.5), (900, 90_000, 0.005)] {
            let short = text(waited(mean_us, max_us, ratio));
            assert!(!short.contains(title), "{short}");
        }
        // A leader says the same.
        let agent = agent("a", waited(40_000, 900_000, 0.25));
        let of_leader = of_agents(vec![agent]);
        assert!(of_leader.contains(&format!("{title}{expected}")));
    }

    /// `behind` of the workers of a node drop requests, and all others keep up if it is one.
    fn dropping(behind: u64) -> SaturationInfo {
        let worst = WorkerDrops {
            worker: 5,
            cpu: Some(12),
            requests_due: 200,
            backpressure_drops: 150,
        };
        SaturationInfo {
            backpressure_drops: 150,
            workers_behind: Some(behind),
            only_some_workers_behind: behind == 1,
            worst_workers: (behind > 0).then_some(worst).into_iter().collect(),
            client_signals: vec![ClientSignal::Backpressure],
            assessment: SaturationAssessment::ClientSaturated,
            ..Default::default()
        }
    }

    const WORST: &str = "worker 5 (CPU 12) dropped 150 of its 200 requests (75.0%)";

    #[test]
    fn a_worker_is_named_if_it_is_worse_than_the_others() {
        let text = |behind| {
            report(&TestResult {
                saturation: dropping(behind),
                ..Default::default()
            })
        };
        let one = text(1);
        assert!(
            one.contains(&format!("    Behind others: {WORST}\n")),
            "{one}"
        );
        assert!(one.contains("check what else runs on their CPUs"), "{one}");
        assert!(!one.contains("add more cores"), "{one}");
        // The others do not keep up either.
        let more = text(3);
        assert!(more.contains(&format!("{WORST}, and 2 more\n")), "{more}");
        assert!(more.contains("add more cores or nodes"), "{more}");
        let none = text(0);
        assert!(!none.contains("Behind others"), "{none}");
        assert!(none.contains("add more cores"), "{none}");
    }

    fn agent(id: &str, saturation: SaturationInfo) -> AgentSection {
        let result = TestResult {
            saturation,
            ..Default::default()
        };
        AgentSection {
            id: id.into(),
            status: "completed".into(),
            figures: document(&result, None, None).figures,
            ..Default::default()
        }
    }

    fn of_agents(agents: Vec<AgentSection>) -> String {
        let document = ResultDocument::of_agents(1.0, &Default::default(), agents);
        Report(&document).to_string()
    }

    #[test]
    fn a_report_names_the_agents_whose_workers_are_behind() {
        let one = of_agents(vec![agent("a", dropping(1)), agent("b", dropping(1))]);
        assert!(one.contains("only some workers"), "{one}");
        let after = one.split("    a: ").nth(1).unwrap();
        let line = format!("      behind others: {WORST}");
        assert_eq!(after.lines().nth(1), Some(line.as_str()), "{one}");
        // The others of one agent do not keep up either.
        let more = of_agents(vec![agent("a", dropping(1)), agent("b", dropping(0))]);
        assert!(more.contains("add more cores or nodes"), "{more}");
        assert_eq!(more.matches("behind others").count(), 1, "{more}");
    }

    #[test]
    fn a_report_says_what_came_of_fast_open_if_it_was_used() {
        let used = Counts {
            fast_open: FastOpenCounts {
                accepted: 7,
                no_cookie: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let text = report(&with(used, 0));
        let line = "  TCP Fast Open:            7 of 8 connections (1 had no cookie)\n";
        assert!(text.contains(line), "{text}");
        assert!(!report(&with(Counts::default(), 0)).contains("Fast Open"));
    }

    #[test]
    fn a_report_shows_control_characters_without_obeying_them() {
        let hostile = "x\x1b[2J\ny\u{9b}1m";
        let values = netanvil_types::HeaderValues {
            values: [(hostile.into(), 1)].into(),
            other: 0,
        };
        let mut first_errors = FirstErrors::default();
        first_errors.add(FailureKind::Rejected, 1.0, hostile);
        let counts = Counts {
            requests: 1,
            errors: 1,
            rejected: 1,
            ..Default::default()
        };
        let result = TestResult {
            first_errors,
            response_header_values: [(hostile.into(), values)].into(),
            ..with(counts, 0)
        };
        let mut document = document(&result, None, None);
        let mut agent = AgentSection {
            id: hostile.into(),
            error: Some(hostile.into()),
            ..Default::default()
        };
        agent.figures.warnings = vec![hostile.into()];
        document.agents = Some(vec![agent]);
        let text = Report(&document).to_string();
        assert!(!text.contains(|c: char| c.is_control() && c != '\n'));
        assert!(!text.lines().any(|line| line.starts_with('y')));
        assert_eq!(
            text.matches("x\\u{1b}[2J\\ny\\u{9b}1m").count(),
            6,
            "{text}"
        );
    }

    fn update() -> ProgressUpdate {
        ProgressUpdate {
            elapsed: Duration::from_secs(10),
            measured: Duration::from_secs(8),
            remaining: Duration::from_secs(61),
            current_rps: 95.0,
            target_rps: 100.0,
            counts: Counts {
                requests: 760,
                errors: 2,
                ..Default::default()
            },
            window: Default::default(),
            latencies: Default::default(),
            first_errors: Default::default(),
            backpressure_drops: 0,
            saturation: Default::default(),
            packets: Default::default(),
            controller_state: Vec::new(),
        }
    }

    #[test]
    fn the_progress_line_has_the_throughput_if_there_is_any() {
        let mut update = update();
        update.window.latency_p99_ns = Some(12_340_000);
        let quiet = "[ 1m01s remaining]      95.0 req/s  |  p99    12.3ms  |  \
                     total      760  errors 2";
        assert_eq!(ProgressLine(&update).to_string(), quiet);
        // Of the measured time, without the warmup.
        update.counts.bytes_sent = 8_000_000;
        let busy = "[ 1m01s remaining]      95.0 ops/s  |      8.0 Mbps send  |  \
                    total      760  errors 2";
        assert_eq!(ProgressLine(&update).to_string(), busy);
    }

    #[test]
    fn the_progress_line_names_the_worst_worker() {
        let mut update = update();
        update.saturation = dropping(3);
        let line = ProgressLine(&update).to_string();
        let end = format!("  [CLIENT SATURATED]  [{WORST}, and 2 more]");
        assert!(line.ends_with(&end), "{line}");
        update.saturation = dropping(0);
        let line = ProgressLine(&update).to_string();
        assert!(line.ends_with("  [CLIENT SATURATED]"), "{line}");
    }
}
