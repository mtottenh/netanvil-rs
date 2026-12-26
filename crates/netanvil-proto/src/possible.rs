//! What an agent can say about a test.
//!
//! A leader keeps it, adds it up with what the other agents say, stores it and shows it to
//! everybody. Somebody who has taken over an agent can write anything there. So whatever
//! comes from one goes through [`Possible`] first, before anything else is done with it.
//!
//! All types are taken apart here without `..`. Whoever adds a field has to decide what can
//! be in it.

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use netanvil_metrics::LatencyHistograms;
use netanvil_types::{
    header_value_bytes, merge_header_counts, ConnectionUse, FastOpenCounts, FirstErrors,
    HeaderCounts, PacketCounterDeltas, SaturationInfo, SignalValues, TestConfig, WorkerDrops,
    MAX_DURATION, MAX_HEADER_VALUE_BYTES, MAX_WORST_WORKERS,
};

use crate::cluster::{
    Counts, Details, Load, NodeResult, SignalReport, Tally, TestOutcome, TestReport, WindowReport,
};
use crate::watch::Thread;

/// More I/O workers than any machine has.
const MAX_WORKERS: usize = 1 << 16;

/// More requests than any agent sends: a billion per second for 50 days. The numbers of a
/// thousand agents can be added up.
const MAX_COUNT: u64 = 1 << 52;

/// More than any ratio, rate, or number of milliseconds.
const MAX_FIGURE: f64 = 1e18;

/// More than [`MAX_COUNT`] values of
/// [`MAX_SIGNAL_VALUE`](netanvil_types::MAX_SIGNAL_VALUE). The sum of a thousand agents is
/// still a number.
const MAX_SIGNAL_SUM: f64 = 1e300;

/// An agent has a few sentences about its machine at most.
pub const MAX_WARNINGS: usize = 100;
pub const MAX_WARNING_BYTES: usize = 16 * 1024;

/// More threads of a test than any agent has.
pub const MAX_THREADS: usize = 2_048;

/// An agent sends half as much of its log at a time, and the rest later.
const MAX_LINE_BYTES: usize = 128 * 1024;

/// An agent repeats fewer.
const MAX_LONGEST_DELAYS: usize = 100;

/// In [`LeftOut`].
pub const WARNINGS: &str = "warnings";

/// What an agent has said too much of, for people.
pub type LeftOut = BTreeSet<&'static str>;

/// What there can be in the reports and the result of a test. The rest is left out, but a
/// number that cannot be one is an error: then the others mean nothing either.
pub struct Possible {
    headers: HashSet<String>,
    signals: HashSet<String>,
}

impl Possible {
    pub fn of(test: &TestConfig) -> Self {
        // Only the agents that send HTTP requests have any.
        let http = || test.protocol.http().into_iter();
        let headers = http().flat_map(|http| &http.tracked_response_headers);
        let signals = http().flat_map(|http| &http.response_signal_headers);
        Self {
            headers: headers.cloned().collect(),
            signals: signals.map(|s| s.signal_name().to_string()).collect(),
        }
    }

    pub fn in_report(&self, report: &mut TestReport) -> Result<LeftOut, String> {
        let TestReport {
            // The leader compares it with its own.
            test: _,
            // Only the lease of the agent itself depends on it.
            at_ms: _,
            phase: _,
            // It is shortened when it becomes that of the node, and is not kept otherwise.
            error: _,
            invalid: _,
            warnings,
            workers,
            window,
            details,
        } = report;
        let mut left_out = LeftOut::new();
        limit_warnings(warnings, &mut left_out);
        check_workers(*workers)?;
        if let Some(window) = window {
            self.in_window(window, &mut left_out)?;
        }
        if let Some(details) = details {
            limit_details(details, &mut left_out);
        }
        Ok(left_out)
    }

    fn in_window(&self, window: &mut WindowReport, left_out: &mut LeftOut) -> Result<(), String> {
        let WindowReport {
            // An agent that skips some has no other effect than one whose reports are lost.
            seq: _,
            elapsed_secs,
            totals,
            measured,
            histograms,
            warmup,
            signals,
            header_counts,
            packets,
            backpressure_drops,
            first_errors,
            target_rps,
            in_flight,
            saturation,
            load,
        } = window;
        check_time("elapsed_secs", *elapsed_secs)?;
        check_counts(totals)?;
        check_counts(measured)?;
        check_histograms(histograms)?;
        warmup.as_ref().map_or(Ok(()), check_histograms)?;
        let before = signals.len();
        signals.retain(|name, values| self.signals.contains(name) && can_be_added(values));
        if signals.len() < before {
            left_out.insert("signals that the test does not have, or that are too large");
        }
        signals.values().try_for_each(check_signal)?;
        self.limit_headers(header_counts, left_out)?;
        check_packets(packets)?;
        check_count("backpressure_drops", *backpressure_drops)?;
        limit_errors(first_errors, left_out)?;
        check_figures("target_rps", &[*target_rps])?;
        check_count("in_flight", *in_flight)?;
        load.as_mut()
            .map_or(Ok(()), |load| limit_load(load, left_out))?;
        limit_saturation(saturation, left_out)
    }

    /// The result must not be less than what the agent has `reported` before.
    pub fn in_outcome(
        &self,
        outcome: &mut TestOutcome,
        reported: Option<&WindowReport>,
    ) -> Result<LeftOut, String> {
        let TestOutcome {
            // As in a report.
            error: _,
            result,
        } = outcome;
        let mut left_out = LeftOut::new();
        if let Some(result) = result {
            self.in_result(result, &mut left_out)?;
            check_not_less(result, reported)?;
        }
        Ok(left_out)
    }

    fn in_result(&self, result: &mut NodeResult, left_out: &mut LeftOut) -> Result<(), String> {
        let NodeResult {
            duration_secs,
            last_sent_secs,
            workers,
            tally,
            saturation,
            // Never comes from an agent.
            is_partial: _,
        } = result;
        check_time("duration_secs", *duration_secs)?;
        check_time("last_sent_secs", *last_sent_secs)?;
        check_workers(*workers)?;
        self.in_tally(tally, left_out)?;
        limit_saturation(saturation, left_out)
    }

    fn in_tally(&self, tally: &mut Tally, left_out: &mut LeftOut) -> Result<(), String> {
        let Tally {
            counts,
            backpressure_drops,
            abandoned_requests,
            packets,
            histograms,
            latency_overflow_count,
            header_counts,
            stuck_threads,
            first_errors,
        } = tally;
        check_counts(counts)?;
        check_count("backpressure_drops", *backpressure_drops)?;
        for (name, count) in [
            ("abandoned_requests", abandoned_requests),
            ("latency_overflow_count", latency_overflow_count),
            ("stuck_threads", stuck_threads),
        ] {
            check_count(name, count.unwrap_or(0))?;
        }
        check_packets(packets)?;
        check_histograms(histograms)?;
        self.limit_headers(header_counts, left_out)?;
        limit_errors(first_errors, left_out)
    }

    fn limit_headers(
        &self,
        counts: &mut HeaderCounts,
        left_out: &mut LeftOut,
    ) -> Result<(), String> {
        let before = counts.len();
        counts.retain(|name, _| self.headers.contains(name));
        if counts.len() < before {
            left_out.insert("headers that the test does not track");
        }
        for header in counts.values() {
            let all = header.values.values().chain([&header.other]);
            let sum = all.fold(0, |sum: u64, count| sum.saturating_add(*count));
            check_count("a number of responses", sum)?;
        }
        let values = counts.values().flat_map(|header| header.values.keys());
        let bytes: usize = values.map(|value| header_value_bytes(value)).sum();
        if bytes > MAX_HEADER_VALUE_BYTES {
            let mut limited = HeaderCounts::new();
            merge_header_counts(&mut limited, counts);
            *counts = limited;
            left_out.insert("values of headers");
        }
        Ok(())
    }
}

fn check_time(name: &str, secs: f64) -> Result<(), String> {
    // A test can end later than it should, and wait for its last requests.
    match Duration::try_from_secs_f64(secs) {
        Ok(time) if time <= 2 * MAX_DURATION => Ok(()),
        _ => Err(format!("{name} cannot be a time in a test: {secs}")),
    }
}

fn check_nanos(name: &str, ns: u64) -> Result<(), String> {
    check_time(name, Duration::from_nanos(ns).as_secs_f64())
}

/// For rates, ratios and milliseconds.
fn check_figures(name: &str, values: &[f64]) -> Result<(), String> {
    let is_one = |value: &&f64| (0.0..=MAX_FIGURE).contains(*value);
    match values.iter().find(|value| !is_one(value)) {
        None => Ok(()),
        Some(value) => Err(format!("{name} cannot be {value}")),
    }
}

fn check_count(name: &str, count: u64) -> Result<(), String> {
    match count > MAX_COUNT {
        false => Ok(()),
        true => Err(format!("{name} cannot be {count}")),
    }
}

fn check_workers(workers: usize) -> Result<(), String> {
    match workers > MAX_WORKERS {
        false => Ok(()),
        true => Err(format!("no agent has {workers} workers")),
    }
}

fn check_counts(counts: &Counts) -> Result<(), String> {
    let Counts {
        requests,
        errors,
        rejected,
        not_connected,
        timeouts,
        client_errors,
        unanswered,
        not_issued,
        generator_errors,
        in_flight_drops,
        // These can be larger than any number of requests. Their sum has a limit.
        bytes_sent: _,
        bytes_received: _,
        md5_mismatches,
        event_log_drops,
        connection_wait_ns: _,
        fast_open:
            FastOpenCounts {
                accepted,
                no_cookie,
                ignored,
                lost,
            },
    } = counts;
    for (name, count) in [
        ("requests", requests),
        ("rejected", rejected),
        ("not_connected", not_connected),
        ("timeouts", timeouts),
        ("client_errors", client_errors),
        ("unanswered", unanswered),
        ("not_issued", not_issued),
        ("generator_errors", generator_errors),
        ("in_flight_drops", in_flight_drops),
        ("md5_mismatches", md5_mismatches),
        ("event_log_drops", event_log_drops),
        ("fast_open.accepted", accepted),
        ("fast_open.no_cookie", no_cookie),
        ("fast_open.ignored", ignored),
        ("fast_open.lost", lost),
    ] {
        check_count(name, *count)?;
    }
    match errors > requests {
        false => Ok(()),
        true => Err(format!("{errors} of {requests} requests cannot fail")),
    }
}

fn check_packets(packets: &PacketCounterDeltas) -> Result<(), String> {
    let PacketCounterDeltas {
        sent,
        received,
        lost,
        given_up,
        surplus,
    } = packets;
    [sent, received, lost, given_up, surplus]
        .into_iter()
        .try_for_each(|count| check_count("a number of datagrams", *count))
}

fn check_histograms(histograms: &LatencyHistograms) -> Result<(), String> {
    // One with another range cannot even be read.
    let LatencyHistograms {
        response_time,
        service_time,
    } = histograms;
    check_count("the number of latencies", response_time.len())?;
    check_count("the number of latencies", service_time.len())
}

fn can_be_added(values: &SignalReport) -> bool {
    let SignalValues {
        sum,
        count: _,
        max,
        last,
        last_at: _,
    } = values;
    [sum, max, last]
        .into_iter()
        .all(|value| value.abs() <= MAX_SIGNAL_SUM)
}

fn check_signal(values: &SignalReport) -> Result<(), String> {
    let SignalValues {
        sum: _,
        count,
        max: _,
        last: _,
        last_at,
    } = values;
    check_count("the number of values of a signal", *count)?;
    check_time("last_at", *last_at)
}

fn limit_errors(errors: &mut FirstErrors<f64>, left_out: &mut LeftOut) -> Result<(), String> {
    if errors.shorten() {
        left_out.insert("messages of errors");
    }
    let mut times = errors.iter().map(|(_, at, _)| at);
    times.try_for_each(|at| check_time("the time of an error", at))
}

fn limit_warnings(warnings: &mut Vec<String>, left_out: &mut LeftOut) {
    let before = warnings.len();
    let (mut kept, mut bytes) = (0, 0);
    warnings.retain(|warning| {
        let fits = kept < MAX_WARNINGS && bytes + warning.len() <= MAX_WARNING_BYTES;
        if fits {
            kept += 1;
            bytes += warning.len();
        }
        fits
    });
    if warnings.len() < before {
        left_out.insert(WARNINGS);
    }
}

fn limit_load(load: &mut Load, left_out: &mut LeftOut) -> Result<(), String> {
    let Load {
        secs,
        due,
        dropped,
        dropped_measured,
        delayed,
        // Those of all requests together can be any time. Only differences and their means
        // are shown.
        timer_delay_ns: _,
        worker_delay_ns: _,
        task_delay_ns: _,
        longest_delays_ns,
    } = load;
    check_time("load.secs", *secs)?;
    check_figures("load.due", &[*due])?;
    for count in [dropped, dropped_measured, delayed] {
        check_count("a number of requests", *count)?;
    }
    if longest_delays_ns.len() > MAX_LONGEST_DELAYS {
        longest_delays_ns.truncate(MAX_LONGEST_DELAYS);
        left_out.insert("delays of earlier windows");
    }
    longest_delays_ns
        .iter()
        .try_for_each(|ns| check_nanos("a delay", *ns))
}

/// All of this is only shown, so nothing in it is a reason to refuse the rest.
fn limit_details(details: &mut Details, left_out: &mut LeftOut) {
    let Details { threads, lines } = details;
    if threads.len() > MAX_THREADS {
        threads.truncate(MAX_THREADS);
        left_out.insert("threads");
    }
    threads.iter_mut().for_each(Thread::make_harmless);
    let mut room = MAX_LINE_BYTES;
    let before = lines.len();
    lines.retain(|line| {
        let fits = line.bytes() <= room;
        room = if fits { room - line.bytes() } else { 0 };
        fits
    });
    if lines.len() < before {
        left_out.insert("lines of its log");
    }
}

/// Each reason is there once.
fn limit_reasons<T: PartialEq + Copy>(reasons: &mut Vec<T>, left_out: &mut LeftOut) {
    let mut different = Vec::new();
    for reason in reasons.iter() {
        if !different.contains(reason) {
            different.push(*reason);
        }
    }
    if different.len() < reasons.len() {
        *reasons = different;
        left_out.insert("reasons for a bottleneck");
    }
}

fn limit_saturation(info: &mut SaturationInfo, left_out: &mut LeftOut) -> Result<(), String> {
    let SaturationInfo {
        backpressure_drops,
        backpressure_ratio,
        workers_behind,
        only_some_workers_behind: _,
        worst_workers,
        timer_delay_mean_ns,
        timer_delay_max_ns,
        worker_delay_mean_ns,
        worker_delay_max_ns,
        task_delay_mean_ns,
        task_delay_max_ns,
        scheduling_delay_mean_ns,
        scheduling_delay_max_ns,
        delayed_request_ratio,
        connection_wait_mean_ns,
        connection_wait_max_ns,
        connection_wait_ratio,
        service_time_usual_ns,
        service_time_mean_ns,
        handout_lead_mean_ns,
        spin_ratio,
        rate_achievement,
        cpu_affinity_ratio,
        tcp_rtt_mean_ms,
        tcp_rtt_max_ms,
        tcp_retransmit_ratio,
        assessment: _,
        in_flight_drops,
        in_flight_count,
        in_flight_capacity,
        connections,
        server_signals,
        client_signals,
    } = info;
    check_figures(
        "saturation",
        &[
            *backpressure_ratio,
            *delayed_request_ratio,
            *connection_wait_ratio,
            *spin_ratio,
            *rate_achievement,
            cpu_affinity_ratio.unwrap_or(0.0),
            tcp_rtt_mean_ms.unwrap_or(0.0),
            tcp_rtt_max_ms.unwrap_or(0.0),
            tcp_retransmit_ratio.unwrap_or(0.0),
        ],
    )?;
    for ns in [
        *timer_delay_mean_ns,
        *timer_delay_max_ns,
        *worker_delay_mean_ns,
        *worker_delay_max_ns,
        *task_delay_mean_ns,
        *task_delay_max_ns,
        *scheduling_delay_mean_ns,
        *scheduling_delay_max_ns,
        *connection_wait_mean_ns,
        *connection_wait_max_ns,
        service_time_usual_ns.unwrap_or(0),
        service_time_mean_ns.unwrap_or(0),
        handout_lead_mean_ns.unwrap_or(0),
    ] {
        check_nanos("a delay", ns)?;
    }
    for count in [*backpressure_drops, *in_flight_drops, *in_flight_count] {
        check_count("a number of requests", count)?;
    }
    if let Some(ConnectionUse {
        open,
        waiting,
        at_file_limit: _,
        has_streams: _,
    }) = connections
    {
        check_count("a number of connections", *open)?;
        check_count("a number of requests", *waiting)?;
    }
    check_count("workers_behind", workers_behind.unwrap_or(0))?;
    // Somebody may have asked for any limit.
    *in_flight_capacity = (*in_flight_capacity).min(MAX_COUNT);
    if worst_workers.len() > MAX_WORST_WORKERS {
        worst_workers.truncate(MAX_WORST_WORKERS);
        left_out.insert("workers that are behind");
    }
    for worst in worst_workers {
        let WorkerDrops {
            // Only shown.
            worker: _,
            cpu: _,
            requests_due,
            backpressure_drops,
        } = worst;
        check_count("requests_due", *requests_due)?;
        check_count("backpressure_drops", *backpressure_drops)?;
    }
    limit_reasons(server_signals, left_out);
    limit_reasons(client_signals, left_out);
    Ok(())
}

fn check_not_less(result: &NodeResult, reported: Option<&WindowReport>) -> Result<(), String> {
    let counts = result.tally.counts;
    match reported {
        Some(report) if counts.since(report.measured).is_none() => Err(format!(
            "it is less than what was reported during the test, for example {} instead of {} \
             requests",
            counts.requests, report.measured.requests
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use netanvil_types::{
        ClientSignal, FailureKind, HeaderValues, HttpProtocolConfig, ProtocolConfig, ServerSignal,
    };
    use serde::{Deserialize, Serialize};
    use serde_json::{json, Value};

    use super::*;
    use crate::cluster::{TestPhase, TestRef};

    /// What an agent sends at the end of a test, and what it has sent before.
    #[derive(Serialize, Deserialize)]
    struct Said {
        report: TestReport,
        outcome: TestOutcome,
    }

    fn details() -> Value {
        let part = 0.5;
        let quantiles = json!({ "p50": part, "p90": part, "p99": part });
        json!({
            "threads": [{
                "role": { "worker": 1 },
                "cpus": "1",
                "time": { "works": part, "waits": part },
                "others": {
                    "programs": part,
                    "interrupts": part,
                    "stolen": part,
                    "users": [{ "name": "x", "part": part }],
                    "sibling": { "cpus": "2", "busy": part },
                },
                "silent": part,
                "figures": {
                    "asked": part,
                    "sent": part,
                    "done": part,
                    "response": quantiles,
                    "service": quantiles,
                    "unanswered": part,
                    "late": part,
                    "delays": {
                        "timer": part,
                        "worker": part,
                        "tasks": part,
                        "connection": part,
                        "longest": part,
                    },
                    "in_flight": 1,
                    "waiting": 1,
                    "busy_connections": 1,
                    "too_few_files": true,
                    "in_flight_limit": 1,
                    "failed": { "broken": { "per_sec": part, "total": 1 } },
                },
                "cause": "silent",
            }],
            "lines": [{
                "number": 1,
                "age_ms": 1,
                "level": "info",
                "node": "x",
                "thread": "timer",
                "text": "started",
            }],
        })
    }

    /// Nothing is missing or empty in it.
    fn said() -> Value {
        let counts = Counts {
            requests: 9,
            errors: 1,
            ..Default::default()
        };
        let mut histograms = LatencyHistograms::default();
        histograms.response_time.record(1_000_000).unwrap();
        let mut first_errors = FirstErrors::default();
        first_errors.add(FailureKind::Broken, 1.0, "reset");
        let header = HeaderValues {
            values: [("hit".into(), 9)].into(),
            other: 1,
        };
        let header_counts: HeaderCounts = [("x-cache".into(), header)].into();
        let saturation = SaturationInfo {
            workers_behind: Some(1),
            worst_workers: vec![WorkerDrops {
                worker: 1,
                cpu: Some(1),
                requests_due: 9,
                backpressure_drops: 1,
            }],
            service_time_usual_ns: Some(1),
            service_time_mean_ns: Some(1),
            handout_lead_mean_ns: Some(1),
            cpu_affinity_ratio: Some(0.5),
            tcp_rtt_mean_ms: Some(1.0),
            tcp_rtt_max_ms: Some(1.0),
            tcp_retransmit_ratio: Some(0.1),
            in_flight_capacity: 9,
            server_signals: vec![ServerSignal::Errors],
            client_signals: vec![ClientSignal::Errors],
            connections: Some(ConnectionUse {
                open: 9,
                waiting: 1,
                at_file_limit: true,
                has_streams: true,
            }),
            ..Default::default()
        };
        let window = WindowReport {
            seq: 1,
            elapsed_secs: 1.0,
            totals: counts,
            measured: counts,
            histograms: histograms.clone(),
            warmup: Some(LatencyHistograms::default()),
            signals: [("load".into(), SignalValues::new(1.0, 1.0))].into(),
            header_counts: header_counts.clone(),
            packets: PacketCounterDeltas::default(),
            backpressure_drops: 1,
            first_errors: first_errors.clone(),
            target_rps: 9.0,
            in_flight: 1,
            saturation: saturation.clone(),
            load: Some(Load {
                secs: 1.0,
                due: 9.0,
                longest_delays_ns: vec![1],
                ..Default::default()
            }),
        };
        let result = NodeResult {
            duration_secs: 1.0,
            last_sent_secs: 1.0,
            workers: 1,
            tally: Tally {
                counts,
                backpressure_drops: 1,
                abandoned_requests: Some(1),
                packets: PacketCounterDeltas::default(),
                histograms,
                latency_overflow_count: Some(1),
                header_counts,
                stuck_threads: Some(1),
                first_errors,
            },
            saturation,
            is_partial: false,
        };
        let said = Said {
            report: TestReport {
                test: TestRef {
                    test_id: "t".into(),
                    leader_id: "l".into(),
                },
                at_ms: 1,
                phase: TestPhase::Running,
                error: Some("why".into()),
                invalid: true,
                warnings: vec!["few ports".into()],
                workers: 1,
                window: Some(window),
                details: Some(serde_json::from_value(details()).unwrap()),
            },
            outcome: TestOutcome {
                error: Some("why".into()),
                result: Some(result),
            },
        };
        serde_json::to_value(said).unwrap()
    }

    fn possible() -> Possible {
        Possible::of(&TestConfig {
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                tracked_response_headers: vec!["x-cache".into()],
                response_signal_headers: serde_json::from_value(json!([{"header": "load"}]))
                    .unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// What a leader keeps of this, and what is left out.
    fn heard(said: &Value) -> Result<(Said, LeftOut), String> {
        let mut said: Said = serde_json::from_value(said.clone()).map_err(|e| e.to_string())?;
        let possible = possible();
        let mut left_out = possible.in_report(&mut said.report)?;
        left_out.extend(possible.in_outcome(&mut said.outcome, None)?);
        Ok((said, left_out))
    }

    /// The paths of all values in this one.
    fn paths(value: &Value, path: String, all: &mut Vec<String>) {
        let below = |name: &str| format!("{path}/{name}");
        match value {
            Value::Object(fields) => fields.iter().for_each(|(k, v)| paths(v, below(k), all)),
            Value::Array(items) => {
                let items = items.iter().enumerate();
                items.for_each(|(i, item)| paths(item, below(&i.to_string()), all));
            }
            Value::Null => panic!("{path} is not in the sample"),
            _ => {}
        }
        all.push(path);
    }

    fn all_paths(value: &Value) -> Vec<String> {
        let mut all = Vec::new();
        paths(value, String::new(), &mut all);
        all
    }

    #[test]
    fn what_an_agent_of_this_release_says_stays_as_it_is() {
        let all = said();
        let (kept, left_out) = heard(&all).unwrap();
        assert_eq!(serde_json::to_value(kept).unwrap(), all);
        assert!(left_out.is_empty(), "{left_out:?}");
    }

    #[test]
    fn no_number_is_beyond_what_can_be_added_up() {
        // They are not added up, or their sum has a limit.
        let any = [
            "timer_delay_ns",
            "worker_delay_ns",
            "task_delay_ns",
            "at_ms",
            "seq",
            "worker",
            "cpu",
            "bytes_sent",
            "bytes_received",
            "connection_wait_ns",
        ];
        let is_any = |path: &str| any.iter().any(|name| path.ends_with(&format!("/{name}")));
        // The signal is left out as a whole.
        let is_value = |path: &str| path.contains("/signals/load/") && !path.ends_with("count");
        let mut numbers = 0;
        let is_detail = |path: &String| path.starts_with("/report/details/");
        for path in all_paths(&said()).into_iter().filter(|p| !is_detail(p)) {
            let mut said = said();
            let number = said.pointer_mut(&path).unwrap();
            let wrong = match number {
                Value::Number(n) if n.is_f64() => [json!(-1.0), json!(1e301)],
                Value::Number(_) => [json!(-1), json!(u64::MAX)],
                _ => continue,
            };
            numbers += 1;
            for wrong in wrong {
                let is_negative = wrong.to_string().starts_with('-');
                // As from another release.
                let is_unknown = is_negative && wrong.is_i64() && path.contains("/load/");
                *said.pointer_mut(&path).unwrap() = wrong.clone();
                match heard(&said) {
                    Ok((kept, _)) if is_unknown && path.starts_with("/report/window/load/") => {
                        assert_eq!(kept.report.window.unwrap().load, None, "{path}");
                    }
                    Err(_) => assert!(is_negative || !is_any(&path), "{path}: {wrong}"),
                    Ok(_) if is_any(&path) => assert!(!is_negative, "{path}"),
                    Ok((kept, left_out)) if is_value(&path) && !path.ends_with("last_at") => {
                        let signals = kept.report.window.unwrap().signals;
                        // One below 0 is as good as any other.
                        assert_eq!(signals.is_empty(), !is_negative, "{path}");
                        assert_eq!(left_out.is_empty(), is_negative, "{path}");
                    }
                    Ok((kept, _)) => {
                        assert!(path.ends_with("in_flight_capacity"), "{path}: {wrong}");
                        let kept = serde_json::to_value(kept).unwrap();
                        assert_eq!(kept.pointer(&path), Some(&json!(MAX_COUNT)));
                    }
                }
            }
        }
        assert!(numbers > 100, "{numbers}");
    }

    fn largest(value: &Value) -> f64 {
        let all: Vec<_> = match value {
            Value::Object(fields) => fields.values().map(largest).collect(),
            Value::Array(items) => items.iter().map(largest).collect(),
            value => vec![value.as_f64().unwrap_or(0.0)],
        };
        all.into_iter().fold(0.0, f64::max)
    }

    /// They are not worth more than what else it says.
    #[test]
    fn nothing_in_the_details_makes_a_report_unusable() {
        let paths = all_paths(&said()).into_iter();
        for path in paths.filter(|path| path.starts_with("/report/details/")) {
            for wrong in [
                json!(-1.0),
                json!(1e301),
                json!(u64::MAX),
                json!("x"),
                json!(null),
            ] {
                let mut said = said();
                *said.pointer_mut(&path).unwrap() = wrong.clone();
                let (kept, left_out) = heard(&said).unwrap_or_else(|e| panic!("{path}: {e}"));
                assert!(left_out.is_empty(), "{path}");
                let threads = kept.report.details.unwrap_or_default().threads;
                let largest = largest(&serde_json::to_value(threads).unwrap());
                let whole = ["in_flight", "waiting", "limit", "connections", "total"];
                let is_whole = whole.iter().any(|name| path.ends_with(name));
                assert!(is_whole || largest < 1e16, "{path}: {wrong}");
            }
        }
    }

    /// Whatever is made longer, in any place.
    #[test]
    fn an_agent_cannot_make_a_leader_keep_much() {
        let mut limited = LeftOut::new();
        for path in all_paths(&said()) {
            // Not kept, or shortened with that of any other error.
            if path.is_empty() || path.contains("/test/") || path.ends_with("/error") {
                continue;
            }
            let mut said = said();
            let value = said.pointer_mut(&path).unwrap();
            match value {
                Value::String(text) => *text = "x".repeat(1 << 20),
                Value::Array(items) => *items = vec![items[0].clone(); 20_000],
                Value::Object(fields) => {
                    let first = fields.values().next().unwrap().clone();
                    let more = (0..20_000).map(|i| (format!("{i:0100}"), first.clone()));
                    fields.extend(more);
                }
                _ => continue,
            }
            let Ok((kept, left_out)) = heard(&said) else {
                continue;
            };
            let size = serde_json::to_string(&kept).unwrap().len();
            // A thread has many figures, but its last ones replace the others.
            let most = if path.ends_with("/threads") {
                1500
            } else {
                400
            };
            assert!(size < most << 10, "{path}: {size}");
            limited.extend(left_out);
        }
        // Everything that can be too much was so in one of them.
        assert_eq!(limited.len(), 10, "{limited:?}");
    }

    #[test]
    fn a_report_has_a_limited_number_of_warnings() {
        for (sent, kept) in [(MAX_WARNINGS, MAX_WARNINGS), (10_000, MAX_WARNINGS)] {
            let mut said = said();
            said["report"]["warnings"] = json!(vec!["x"; sent]);
            let (heard, left_out) = heard(&said).unwrap();
            assert_eq!(heard.report.warnings.len(), kept);
            assert_eq!(left_out.contains(WARNINGS), sent > kept);
        }
    }

    #[test]
    fn a_report_has_a_limited_number_of_delays() {
        for (sent, kept) in [(MAX_LONGEST_DELAYS, MAX_LONGEST_DELAYS), (10_000, 100)] {
            let mut said = said();
            said["report"]["window"]["load"]["longest_delays_ns"] = json!(vec![1; sent]);
            let (heard, left_out) = heard(&said).unwrap();
            let load = heard.report.window.unwrap().load.unwrap();
            assert_eq!(load.longest_delays_ns.len(), kept);
            assert_eq!(left_out.is_empty(), sent == kept);
        }
    }

    /// Only the number of the others is known.
    #[test]
    fn values_of_headers_that_are_left_out_are_counted() {
        let mut said = said();
        let path = "/outcome/result/tally/header_counts/x-cache/values";
        let values = (0..20_000).map(|i| (format!("{i}"), json!(2)));
        *said.pointer_mut(path).unwrap() = Value::Object(values.collect());
        let (kept, _) = heard(&said).unwrap();
        let header = &kept.outcome.result.unwrap().tally.header_counts["x-cache"];
        assert!(header.values.len() < 10_000);
        let sum = header.values.values().sum::<u64>() + header.other;
        assert_eq!(sum, 40_000 + 1);
    }
}
