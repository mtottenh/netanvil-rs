//! What the commands `test` and `leader` leave behind: a report or a JSON
//! document on stdout, and an exit code. Nothing else goes to stdout.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use netanvil_core::{Report, TestResult};
use netanvil_distributed::result_store::{StoredNodeResult, StoredTestResult};
use netanvil_types::text::printable;
use netanvil_types::{ClientSignal, Verdict, WorkerDrops};

use crate::stderr;

/// The arguments or the configuration are wrong. The same as clap's.
pub const USAGE: u8 = 2;
/// The test was completed, but did not meet all criteria.
const NOT_PASSED: u8 = 3;

/// Why a command does not succeed, and its exit code. The codes are documented
/// in netanvil-cli(1), and scripts depend on them.
pub struct Failure {
    pub error: anyhow::Error,
    pub code: u8,
    /// A document with the error was written to stdout already.
    pub reported: bool,
}

impl Failure {
    pub fn usage(error: impl Into<anyhow::Error>) -> Self {
        Self {
            code: USAGE,
            ..error.into().into()
        }
    }
}

/// Anything but the arguments: the test could not be started or completed.
impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            code: 1,
            reported: false,
        }
    }
}

#[derive(clap::Args)]
pub struct OutputArgs {
    /// Output format: "text" (human-readable) or "json" (machine-readable).
    /// Both go to stdout, everything else to stderr
    #[arg(id = "output", long, default_value = "text", value_parser = OutputFormat::parse)]
    pub format: OutputFormat,
}

/// Output format for test results.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutputFormat {
    /// Human-readable table (default)
    Text,
    /// One JSON document
    Json,
}

impl OutputFormat {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "text" | "table" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err("use text or json".into()),
        }
    }

    /// The format that arguments ask for, even if others of them are wrong.
    pub fn of(arguments: &[std::ffi::OsString]) -> Self {
        let mut format = Self::Text;
        let mut arguments = arguments.iter().map(|a| a.to_string_lossy());
        while let Some(argument) = arguments.next() {
            let value = match argument.strip_prefix("--output") {
                Some("") => arguments.next(),
                Some(value) => value.strip_prefix('=').map(|v| v.to_owned().into()),
                None => None,
            };
            if let Some(Ok(given)) = value.map(|v| Self::parse(&v)) {
                format = given;
            }
        }
        format
    }

    /// Print what is left to print if there is no result. The error itself has
    /// to go to stderr.
    pub fn failure(self, error: &str) {
        if self == Self::Json {
            // Nothing more can be done if this fails as well.
            let _ = print_json(serde_json::json!({ "error": error }));
        }
    }
}

/// Print the result of a test and turn it into an exit code. `error` says why it
/// is not the result of the whole test.
pub fn finish(
    result: &impl Printable,
    verdict: &Verdict,
    error: Option<anyhow::Error>,
    format: OutputFormat,
) -> Result<ExitCode, Failure> {
    match format {
        OutputFormat::Text => {
            let mut text = result.report().context("cannot format the result")?;
            judge(&mut text, verdict, error.as_ref()).context("cannot format the result")?;
            print(&text)?;
        }
        OutputFormat::Json => {
            let mut document = result.json().context("cannot serialize the result")?;
            document["verdict"] =
                serde_json::to_value(verdict).context("cannot serialize the verdict")?;
            if let Some(error) = &error {
                document["error"] = format!("{error:#}").into();
            }
            print_json(document)?;
        }
    }
    if let Some(error) = error {
        return Err(Failure {
            reported: true,
            ..error.into()
        });
    }
    if !verdict.passed {
        for failure in verdict.not_met() {
            note(format_args!("Not met: {failure}\n"));
        }
        return Ok(NOT_PASSED.into());
    }
    Ok(ExitCode::SUCCESS)
}

fn judge(out: &mut String, verdict: &Verdict, error: Option<&anyhow::Error>) -> std::fmt::Result {
    writeln!(out)?;
    writeln!(out, "{}", if verdict.passed { "PASSED" } else { "FAILED" })?;
    for criterion in &verdict.criteria {
        let state = if criterion.met { "met    " } else { "not met" };
        writeln!(out, "  {state}  {criterion}")?;
    }
    for note in &verdict.notes {
        writeln!(out, "  Note: {note}")?;
    }
    if let Some(error) = error {
        writeln!(out, "  Not the complete result: {error:#}")?;
    }
    Ok(())
}

fn print_json(document: serde_json::Value) -> anyhow::Result<()> {
    print(&format!("{document:#}\n"))
}

/// Unlike `print!`, this does not panic if nobody reads it.
pub fn print(text: &str) -> anyhow::Result<()> {
    if stderr::is_stdout() {
        // What was said before belongs above it.
        stderr::get().flush();
    }
    if std::io::stdout().is_terminal() {
        // A view would take it along when it goes.
        stderr::get().wait_for_terminal();
    }
    let mut stdout = std::io::stdout().lock();
    let written = stdout.write_all(text.as_bytes());
    written
        .and_then(|()| stdout.flush())
        .context("cannot write the result to stdout")
}

/// Print to stderr. Unlike `eprint!`, this does not panic if stderr is closed or
/// full: that must not cost anybody the result. After a signal, it does not wait.
pub fn note(text: std::fmt::Arguments) {
    stderr::get().write(text.to_string().as_bytes());
}

/// Nothing but the progress goes to the log from here.
#[cfg(test)]
pub const MODULE: &str = module_path!();

/// Shows on stderr how a test is going: in one line on a terminal, and otherwise
/// in the log.
pub struct Progress {
    is_terminal: bool,
    last_logged: Duration,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            is_terminal: std::io::stderr().is_terminal(),
            last_logged: Duration::ZERO,
        }
    }

    pub fn show(&mut self, elapsed: Duration, line: impl std::fmt::Display) {
        const LOG_INTERVAL: Duration = Duration::from_secs(1);
        if self.is_terminal {
            // The next one is better than one that comes too late.
            if !stderr::get().is_behind() {
                note(format_args!("\r{line}"));
            }
        } else if elapsed.saturating_sub(self.last_logged) >= LOG_INTERVAL {
            self.last_logged = elapsed;
            tracing::info!("{}", line.to_string().trim());
        }
    }

    /// Leave the line on a terminal.
    pub fn end(&self) {
        if self.is_terminal {
            note(format_args!("\n"));
        }
    }
}

/// The result of a local or a distributed test.
pub trait Printable {
    fn report(&self) -> Result<String, std::fmt::Error>;
    fn json(&self) -> serde_json::Result<serde_json::Value>;
}

impl Printable for TestResult {
    fn report(&self) -> Result<String, std::fmt::Error> {
        Ok(Report::new(self).to_string())
    }

    fn json(&self) -> serde_json::Result<serde_json::Value> {
        serde_json::to_value(self)
    }
}

impl Printable for StoredTestResult {
    fn report(&self) -> Result<String, std::fmt::Error> {
        let result = self;
        let mut out = String::new();
        writeln!(out)?;
        writeln!(out, "─── Distributed Test Results ───")?;
        writeln!(out, "  Duration:       {:.1}s", result.duration_secs)?;
        writeln!(out, "  Total requests: {}", result.total_requests)?;
        writeln!(out, "  Total errors:   {}", result.total_errors)?;
        for (count, what) in [
            (result.rejected, "answered with an error"),
            (result.not_connected, "no connection"),
            (result.timeouts, "timed out"),
            (result.broken, "exchange failed"),
            (result.client_errors, "client-side failure"),
        ] {
            if let Some(count) = some(count) {
                writeln!(out, "                    {count} {what}")?;
            }
        }
        for (count, what, why) in [
            (
                result.generator_errors,
                "Not generated:  ",
                "generate() failed, nothing sent",
            ),
            (
                result.in_flight_drops,
                "Dropped:        ",
                "in-flight limit reached, not sent",
            ),
            (
                result.abandoned_requests,
                "Abandoned:      ",
                "no answer when the drain timeout expired",
            ),
        ] {
            if let Some(count) = some(count) {
                writeln!(out, "  {what}{count} ({why})")?;
            }
        }
        if let Some(loss) = result.packets.and_then(|p| p.describe_loss()) {
            writeln!(out, "  Packet loss:    {loss}")?;
        }
        if let Some(fast_open) = result.tcp_fast_open {
            writeln!(
                out,
                "  TCP Fast Open:  {} {}",
                fast_open.accepted,
                fast_open.describe()
            )?;
        }
        writeln!(out, "  Avg RPS:        {:.1}", result.request_rate)?;
        if let Some(error_rate) = result.error_rate {
            writeln!(
                out,
                "  Error rate:     {:.4}% of the requests with an outcome",
                error_rate * 100.0
            )?;
        }
        writeln!(out, "  Latency p50:    {}", latency(result.latency_p50_ms))?;
        writeln!(out, "  Latency p90:    {}", latency(result.latency_p90_ms))?;
        writeln!(out, "  Latency p99:    {}", latency(result.latency_p99_ms))?;
        writeln!(
            out,
            "  Service time:   p50 {}, p90 {}, p99 {}",
            latency(result.service_time_p50_ms),
            latency(result.service_time_p90_ms),
            latency(result.service_time_p99_ms)
        )?;
        if let Some(wait) = result.connection_wait_mean_ms.filter(|&ms| ms > 1.0) {
            writeln!(
                out,
                "  Conn. wait:     mean {}, part of the latency",
                latency(Some(wait))
            )?;
        }
        if let (Some(sent), Some(received)) =
            (result.throughput_send_mbps, result.throughput_recv_mbps)
        {
            writeln!(
                out,
                "  Throughput:     {sent:.1} Mbps sent, {received:.1} Mbps received"
            )?;
        }
        writeln!(out, "  Saturation:     {}", saturation(result))?;
        for (header, counts) in &result.response_header_values {
            writeln!(out, "  Values of {}:", printable(header))?;
            for (value, count) in counts.most_common(10) {
                writeln!(out, "    {count:>10} {value}")?;
            }
        }
        if let Some(count) = some(result.md5_mismatches) {
            writeln!(out, "  MD5 mismatches: {count}")?;
        }
        if let Some(count) = some(result.event_log_drops) {
            writeln!(out, "  Event logs:     {count} requests are missing")?;
        }
        writeln!(out, "  Nodes:          {}", result.nodes.len())?;
        for node in &result.nodes {
            writeln!(
                out,
                "    {}: {} reqs, {:.1} RPS, p99={}",
                printable(&node.node_id),
                node.total_requests,
                node.current_rps,
                latency(node.latency_p99_ms),
            )?;
            if let Some(error) = &node.error {
                writeln!(out, "      {}: {}", node.status, printable(error))?;
            }
            let behind = node.workers_behind.unwrap_or(0);
            if let Some(workers) = WorkerDrops::describe_worst(&node.worst_workers, behind) {
                writeln!(out, "      behind others: {workers}")?;
            }
            for warning in &node.warnings {
                writeln!(out, "      warning: {}", printable(warning))?;
            }
        }
        writeln!(out, "────────────────────────────────")?;
        Ok(out)
    }

    fn json(&self) -> serde_json::Result<serde_json::Value> {
        serde_json::to_value(self)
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
    // Agents that are short of capacity in another way say nothing about the cause of
    // the drops. If nobody has any, `describe_all` does not blame single workers.
    let drops = |n: &&StoredNodeResult| n.client_signals.contains(&ClientSignal::Backpressure);
    let mut too_busy = result.nodes.iter().filter(drops);
    let only_some_workers = too_busy.all(|node| node.only_some_workers_behind == Some(true));
    let Some(assessment) = result.saturation else {
        return "unknown".into();
    };
    let client = assessment.is_client_saturated().then(|| {
        let reasons = ClientSignal::describe_all(&result.client_signals, only_some_workers);
        format!("client ({reasons})")
    });
    let server = assessment.is_server_saturated().then(|| "server".into());
    // Which can be the fault of either.
    let too_few = ClientSignal::TooFewConnections;
    let waits = result.client_signals.contains(&too_few);
    let waits = waits.then(|| format!("waits for connections ({})", too_few.describe()));
    let parts: Vec<String> = [client, server, waits].into_iter().flatten().collect();
    match parts.is_empty() {
        true => "none".into(),
        false => parts.join(", and "),
    }
}

#[cfg(test)]
mod tests {
    use netanvil_types::SaturationAssessment;

    use super::*;

    #[test]
    fn waits_for_connections_are_no_fault_of_the_client() {
        use SaturationAssessment::*;
        let report = |assessment, client_signals| {
            let result = StoredTestResult {
                saturation: Some(assessment),
                client_signals,
                ..Default::default()
            };
            saturation(&result)
        };
        let (waits, late) = (ClientSignal::TooFewConnections, ClientSignal::LateStarts);
        let waited = "waits for connections (there were too few connections";
        let client = "client (add more cores or nodes)";
        for (assessment, signals, start) in [
            (Healthy, vec![], "none".to_string()),
            (WaitedForConnections, vec![waits], waited.into()),
            (ClientSaturated, vec![late], client.into()),
            // One agent waits, another is too busy.
            (
                ClientSaturated,
                vec![waits, late],
                format!("{client}, and {waited}"),
            ),
            (
                ServerSaturated,
                vec![waits],
                format!("server, and {waited}"),
            ),
            (
                BothSaturated,
                vec![late, waits],
                format!("{client}, and server, and {waited}"),
            ),
        ] {
            let report = report(assessment, signals);
            assert!(report.starts_with(&start), "{report}");
        }
        assert_eq!(report(ServerSaturated, vec![]), "server");
    }

    #[test]
    fn a_report_names_the_agents_whose_workers_are_behind() {
        let node = |id: &str, workers_behind| StoredNodeResult {
            node_id: id.into(),
            client_signals: vec![ClientSignal::Backpressure],
            workers_behind: Some(workers_behind),
            only_some_workers_behind: Some(workers_behind == 1),
            worst_workers: (workers_behind > 0)
                .then_some(WorkerDrops {
                    worker: 5,
                    cpu: Some(12),
                    requests_due: 200,
                    backpressure_drops: 150,
                })
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let report = |nodes: Vec<StoredNodeResult>| {
            let signals = nodes.iter().flat_map(|n| n.client_signals.clone());
            let result = StoredTestResult {
                client_signals: signals.collect(),
                nodes,
                saturation: Some(SaturationAssessment::ClientSaturated),
                ..Default::default()
            };
            result.report().unwrap()
        };
        let one = report(vec![node("a", 1)]);
        assert!(one.contains("only some workers"), "{one}");
        let line = "behind others: worker 5 (CPU 12) dropped 150 of its 200 requests (75.0%)";
        let after = one.split("    a: ").nth(1).unwrap();
        assert!(after.lines().nth(1).unwrap().trim() == line, "{one}");
        // The other workers of this one do not keep up either.
        let all = report(vec![node("a", 3)]);
        assert!(all.contains("add more cores or nodes"), "{all}");
        // Nor do those of another agent.
        let more = report(vec![node("a", 1), node("b", 0)]);
        assert!(more.contains("add more cores or nodes"), "{more}");
        // One that drops nothing does not matter for the cause of the drops.
        let late = || StoredNodeResult {
            client_signals: vec![ClientSignal::LateStarts],
            ..node("b", 0)
        };
        let other = report(vec![node("a", 1), late()]);
        assert!(other.contains("only some workers"), "{other}");
        // Unless there are none. One worker may still have dropped a few requests.
        let few = StoredNodeResult {
            client_signals: vec![ClientSignal::LateStarts],
            ..node("a", 1)
        };
        let none = report(vec![few, late()]);
        assert!(none.contains("add more cores or nodes"), "{none}");
        let both = report(vec![node("a", 3), node("b", 0)]);
        assert!(both.contains("(75.0%), and 2 more\n"), "{both}");
        assert!(both.contains("add more cores or nodes"), "{both}");
        assert_eq!(both.matches("behind others").count(), 1, "{both}");
    }

    #[test]
    fn a_report_says_what_came_of_fast_open_if_it_was_used() {
        let report = |tcp_fast_open| {
            let result = StoredTestResult {
                tcp_fast_open,
                ..Default::default()
            };
            result.report().unwrap()
        };
        let used = report(Some(netanvil_types::FastOpenCounts {
            accepted: 7,
            no_cookie: 1,
            ..Default::default()
        }));
        let line = "  TCP Fast Open:  7 of 8 connections (1 had no cookie)\n";
        assert!(used.contains(line), "{used}");
        let unused = report(None);
        assert!(!unused.contains("Fast Open"), "{unused}");
    }

    #[test]
    fn a_report_shows_control_characters_without_obeying_them() {
        let hostile = "x\x1b[2J\ny\u{9b}1m";
        let values = netanvil_types::HeaderValues {
            values: [(hostile.into(), 1)].into(),
            other: 0,
        };
        let headers = [(hostile.into(), values)].into();
        let result = StoredTestResult {
            nodes: vec![StoredNodeResult {
                node_id: hostile.into(),
                error: Some(hostile.into()),
                warnings: vec![hostile.into()],
                ..Default::default()
            }],
            response_header_values: headers,
            ..Default::default()
        };
        let report = result.report().unwrap();
        let is_control = |c: char| c.is_control() && c != '\n';
        assert!(!report.contains(is_control), "{report:?}");
        assert!(!report.lines().any(|line| line.starts_with('y')));
        assert_eq!(report.matches("x\\u{1b}[2J\\ny\\u{9b}1m").count(), 5);
        // Exact for programs.
        assert_eq!(result.json().unwrap()["nodes"][0]["node_id"], hostile);
    }

    #[test]
    fn the_format_is_known_even_if_other_arguments_are_wrong() {
        for (arguments, expected) in [
            ("test --ouput json", OutputFormat::Text),
            ("test --output json --what", OutputFormat::Json),
            ("leader --output=JSON", OutputFormat::Json),
            ("test --output", OutputFormat::Text),
            ("test --output text", OutputFormat::Text),
            ("test --output=xml", OutputFormat::Text),
            ("test --output-dir json", OutputFormat::Text),
        ] {
            let arguments: Vec<_> = arguments.split(' ').map(Into::into).collect();
            assert_eq!(OutputFormat::of(&arguments), expected, "{arguments:?}");
        }
    }
}
