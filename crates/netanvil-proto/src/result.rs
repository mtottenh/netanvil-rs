//! The result of a test, as programs read it.
//!
//! There is one format for all: what `test` and `leader` print, what a leader stores and
//! answers, and what an agent answers. `docs/migration.md` has a table of the names.
//!
//! The unit is part of a name: `_ms`, `_secs`, `_rps`, `_mbps`, `_ratio` (0 to 1). What has
//! none is a number of requests, or whatever the name says. `null` means that something is
//! not known or does not apply. It is never written as 0.

use netanvil_metrics::histogram::quantile_ns;
use netanvil_types::{
    ClientSignal, Counts, FailureKind, FastOpenCounts, FirstError, FirstErrors, HeaderCounts,
    LossRange, PacketCounterDeltas, SaturationAssessment, SaturationInfo, ServerSignal, Verdict,
    Waited, WorkerDrops, HIDDEN,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::cluster::{NodeResult, Tally};

/// Goes up when a field is removed or renamed, or changes its meaning, but not when one
/// is added. The formats before this one have no number.
pub const FORMAT_VERSION: u32 = 2;

/// The result of a test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ResultDocument {
    /// 2. It goes up when a field is removed or renamed, or changes its meaning.
    pub format_version: u32,
    /// Why this is not the complete result of the test that was asked for. Missing if it
    /// is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub figures: Figures,
    /// The same for each agent. Missing if there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentSection>>,
    /// Whether the test has passed. Missing in the result of an agent, which does not know
    /// the criteria.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Verdict>,
    /// What went wrong with the control of the rate, and whether somebody held it, for
    /// people to read. Only without a verdict, whose notes would say it, and missing if
    /// there is nothing to say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What an agent did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AgentSection {
    /// What the agent calls itself.
    pub id: String,
    /// Where the leader has reached it.
    pub addr: Option<String>,
    /// The name in the certificate that it has shown there.
    pub certificate: Option<String>,
    /// `completed`, `failed` or `lost`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The last rate that the leader asked for.
    pub target_rps: f64,
    /// How many I/O workers it has, if it has said so.
    #[serde(skip)]
    pub workers: Option<u64>,
    #[serde(flatten)]
    pub figures: Figures,
}

/// What became of the requests, not counting those of the warmup.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Totals {
    /// Requests with an outcome, whatever it was.
    pub total_requests: u64,
    /// Those that did not succeed. The following five add up to it.
    pub total_errors: u64,
    /// Answered with an error by the target.
    pub rejected: Option<u64>,
    /// There was no connection to the target.
    pub not_connected: Option<u64>,
    /// Not answered in time.
    pub timeouts: Option<u64>,
    /// The exchange with the target failed, for example by a reset.
    pub broken: Option<u64>,
    /// The load generator could not issue the request, or not wait for the answer.
    pub client_errors: Option<u64>,
    /// `total_errors` relative to `total_requests`, `null` without any.
    pub error_ratio: Option<f64>,
    /// The first message of each kind of error that has occurred, for people to read.
    pub first_errors: Option<Vec<FirstError>>,
    /// Never sent, because they could not be generated. Not part of `total_requests`.
    pub generator_errors: Option<u64>,
    /// Not sent, because too many others were outstanding.
    pub in_flight_drops: Option<u64>,
    /// Not sent, because a worker was behind.
    pub backpressure_drops: Option<u64>,
    /// Sent or queued, but without an outcome when the drain timeout expired. With
    /// `stuck_threads`, this includes all that they have not reported. `null` before the
    /// end of the test.
    pub abandoned_requests: Option<u64>,
    /// Requests that waited in vain: some of the errors, all `abandoned_requests` and all
    /// `in_flight_drops`. The latencies do not include them, but pass/fail criteria count
    /// them as slower than all others.
    pub unanswered: Option<u64>,
    pub bytes_sent: Option<u64>,
    pub bytes_received: Option<u64>,
    /// Datagrams of UDP and DNS tests, `null` for other protocols.
    pub packets: Option<Packets>,
    /// Connections opened with TCP Fast Open, `null` if there are none.
    pub tcp_fast_open: Option<FastOpenCounts>,
    /// Responses whose body did not have the MD5 in their Content-MD5 header.
    pub md5_mismatches: Option<u64>,
    /// Requests that are missing in the event log.
    pub event_log_drops: Option<u64>,
}

/// What was measured, not counting the warmup.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Figures {
    /// How long requests were being sent.
    pub duration_secs: Option<f64>,
    #[serde(flatten)]
    pub totals: Totals,
    /// Completed requests per second.
    pub request_rate_rps: f64,
    pub throughput_send_mbps: Option<f64>,
    pub throughput_recv_mbps: Option<f64>,
    /// Latencies of the successful requests, from the time when they were due. `null` if
    /// there were none.
    pub latency_p50_ms: Option<f64>,
    pub latency_p90_ms: Option<f64>,
    pub latency_p99_ms: Option<f64>,
    pub latency_max_ms: Option<f64>,
    /// How many took longer than can be recorded. They count as the longest time that can.
    pub latency_overflow_count: Option<u64>,
    /// Of the same requests, without the delay inside the load generator.
    pub service_time_p50_ms: Option<f64>,
    pub service_time_p90_ms: Option<f64>,
    pub service_time_p99_ms: Option<f64>,
    pub service_time_max_ms: Option<f64>,
    /// How often each value of the tracked response headers occurred. Missing if there
    /// are none.
    #[serde(default, skip_serializing_if = "HeaderCounts::is_empty")]
    pub response_header_values: HeaderCounts,
    /// Threads that did not stop in time. What they did since their last report is
    /// missing here.
    pub stuck_threads: Option<u64>,
    /// Whether the load generator or the target was the bottleneck.
    pub saturation: SaturationSection,
    /// Limits of the machine that may have influenced the test, and what can be done
    /// about them. For people to read. Missing if there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// What became of datagrams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Packets {
    pub sent: u64,
    /// Those that were answered.
    pub received: u64,
    /// Those without a reply within the request timeout, or until the end.
    pub lost: u64,
    /// Those that the load generator stopped waiting for before, to send others.
    pub given_up: u64,
    /// Replies more than there were requests. Others may have been taken for the reply to
    /// a lost datagram.
    pub surplus: u64,
    /// The part without a reply, `null` as long as nothing is known about any.
    pub loss_ratio: Option<LossRange>,
}

/// Whether the load generator or the target was the bottleneck.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SaturationSection {
    pub assessment: Option<SaturationAssessment>,
    /// What was noticed about the load generator. It counts as saturated if there is more
    /// than `TooFewConnections`, which can be the fault of either side.
    pub client_signals: Vec<ClientSignal>,
    /// Why the target does.
    pub server_signals: Option<Vec<ServerSignal>>,
    /// Requests dropped because a worker was behind, relative to all that were due.
    pub backpressure_ratio: Option<f64>,
    /// Workers that dropped much more of their requests than the others.
    pub workers_behind: Option<u64>,
    /// Whether all other workers keep up, so that more CPUs do not help.
    pub only_some_workers_behind: Option<bool>,
    /// Up to three of them, starting with the one that dropped the most. Of several
    /// agents, each has its own.
    pub worst_workers: Option<Vec<WorkerDrops>>,
    /// How much later than due requests were handed to the worker. This and the next two
    /// add up to `scheduling_delay_mean_ms`.
    pub timer_delay_mean_ms: Option<f64>,
    pub timer_delay_max_ms: Option<f64>,
    /// How long requests that were due and handed out waited for their worker.
    pub worker_delay_mean_ms: Option<f64>,
    pub worker_delay_max_ms: Option<f64>,
    /// From then until the request ran.
    pub task_delay_mean_ms: Option<f64>,
    pub task_delay_max_ms: Option<f64>,
    /// How much later than due requests started.
    pub scheduling_delay_mean_ms: Option<f64>,
    pub scheduling_delay_max_ms: Option<f64>,
    /// The part of the requests for which that was more than 1 ms.
    pub delayed_request_ratio: Option<f64>,
    /// How long requests waited because all connections or sockets were in use. Part of the
    /// latency, but not of the service time. Includes requests that were given up while they
    /// waited.
    pub connection_wait_mean_ms: Option<f64>,
    pub connection_wait_max_ms: Option<f64>,
    /// The part of the requests that waited for longer than the target then took.
    pub connection_wait_ratio: Option<f64>,
    /// How long the target usually takes for a successful request: the lowest median of any
    /// 100 successive ones, `null` without any. If the mean is much higher, it was slower at
    /// times, or takes very long for some requests. Of several agents, the mean of theirs.
    pub service_time_usual_ms: Option<f64>,
    pub service_time_mean_ms: Option<f64>,
    /// How long before they were due requests were handed out. Not a delay, but the
    /// reserve of the timer thread.
    pub handout_lead_mean_ms: Option<f64>,
    /// The part of their time in which workers had nothing to do but wait for the next due
    /// time.
    pub spin_ratio: Option<f64>,
    /// Completed requests relative to those that were due.
    pub rate_achievement_ratio: Option<f64>,
    /// The part of the sampled reads that arrived on the CPU of their worker.
    pub cpu_affinity_ratio: Option<f64>,
    pub tcp_rtt_mean_ms: Option<f64>,
    pub tcp_rtt_max_ms: Option<f64>,
    /// Retransmissions relative to all segments, on the sampled connections.
    pub tcp_retransmit_ratio: Option<f64>,
}

/// Unknown is `None`, and so are the numbers of an old result that lacks them.
pub(crate) fn ms(ns: Option<u64>) -> Option<f64> {
    ns.map(|ns| ns as f64 / 1e6)
}

fn per_second(count: u64, secs: f64) -> f64 {
    match secs > 0.0 {
        true => count as f64 / secs,
        false => 0.0,
    }
}

impl Default for ResultDocument {
    fn default() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            error: None,
            figures: Figures::default(),
            agents: None,
            verdict: None,
            notes: Vec::new(),
        }
    }
}

impl ResultDocument {
    /// Of several agents, whose results add up to `totals`.
    pub fn of_agents(duration_secs: f64, totals: &Tally, agents: Vec<AgentSection>) -> Self {
        let mut figures = Figures::new(duration_secs, totals);
        figures.saturation = SaturationSection::of_agents(&agents);
        Self {
            figures,
            agents: Some(agents),
            ..Default::default()
        }
    }
}

/// If there is no result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NoResult {
    pub format_version: u32,
    pub error: String,
}

impl NoResult {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            error: error.into(),
        }
    }
}

impl Totals {
    /// `abandoned` is unknown until the end of the test.
    pub fn new(
        counts: &Counts,
        first_errors: &FirstErrors<f64>,
        packets: &PacketCounterDeltas,
        backpressure_drops: u64,
        abandoned: Option<u64>,
    ) -> Self {
        // Without `..`, so that a new number is not forgotten here.
        let Counts {
            requests,
            errors,
            rejected,
            not_connected,
            timeouts,
            client_errors,
            // Below, together with requests that are no errors.
            unanswered: _,
            // Results only say how many `client_errors` there were,
            not_issued: _,
            generator_errors,
            in_flight_drops,
            bytes_sent,
            bytes_received,
            md5_mismatches,
            event_log_drops,
            // and how long these waits were on average.
            connection_wait_ns: _,
            fast_open,
        } = *counts;
        Self {
            total_requests: requests,
            total_errors: errors,
            rejected: Some(rejected),
            not_connected: Some(not_connected),
            timeouts: Some(timeouts),
            broken: Some(counts.broken()),
            client_errors: Some(client_errors),
            error_ratio: counts.error_rate(),
            first_errors: Some(first_errors.list()),
            generator_errors: Some(generator_errors),
            in_flight_drops: Some(in_flight_drops),
            backpressure_drops: Some(backpressure_drops),
            abandoned_requests: abandoned,
            unanswered: Some(Waited::new(counts, abandoned.unwrap_or(0)).unanswered),
            bytes_sent: Some(bytes_sent),
            bytes_received: Some(bytes_received),
            packets: Packets::new(packets),
            tcp_fast_open: fast_open.any(),
            md5_mismatches: Some(md5_mismatches),
            event_log_drops: Some(event_log_drops),
        }
    }

    /// The messages of failed requests can name the targets, tell what these answer, and
    /// quote the code of a plugin. Which kinds of errors there are can be known.
    pub fn hide_messages(&mut self) {
        for error in self.first_errors.iter_mut().flatten() {
            error.message = HIDDEN.into();
        }
    }

    /// Requests that have a latency.
    pub(crate) fn successful(&self) -> u64 {
        self.total_requests.saturating_sub(self.total_errors)
    }

    /// `None` if it is not known.
    pub fn failed(&self, kind: FailureKind) -> Option<u64> {
        match kind {
            FailureKind::Rejected => self.rejected,
            FailureKind::NotConnected => self.not_connected,
            FailureKind::TimedOut => self.timeouts,
            FailureKind::Broken => self.broken,
            FailureKind::ClientError => self.client_errors,
            FailureKind::GeneratorError => self.generator_errors,
        }
    }
}

impl Figures {
    /// `saturation` and `warnings` are left for the caller.
    pub fn new(duration_secs: f64, tally: &Tally) -> Self {
        let counts = &tally.counts;
        let response = |q| ms(quantile_ns(&tally.histograms.response_time, q));
        let service = |q| ms(quantile_ns(&tally.histograms.service_time, q));
        let mbps = |bytes| Some(per_second(bytes, duration_secs) * 8.0 / 1e6);
        Self {
            duration_secs: Some(duration_secs),
            totals: Totals::new(
                counts,
                &tally.first_errors,
                &tally.packets,
                tally.backpressure_drops,
                tally.abandoned_requests,
            ),
            request_rate_rps: per_second(counts.requests, duration_secs),
            throughput_send_mbps: mbps(counts.bytes_sent),
            throughput_recv_mbps: mbps(counts.bytes_received),
            latency_p50_ms: response(0.5),
            latency_p90_ms: response(0.9),
            latency_p99_ms: response(0.99),
            latency_max_ms: response(1.0),
            latency_overflow_count: tally.latency_overflow_count,
            service_time_p50_ms: service(0.5),
            service_time_p90_ms: service(0.9),
            service_time_p99_ms: service(0.99),
            service_time_max_ms: service(1.0),
            response_header_values: tally.header_counts.clone(),
            stuck_threads: tally.stuck_threads,
            saturation: SaturationSection::default(),
            warnings: Vec::new(),
        }
    }

    /// Of one node.
    pub fn of_node(result: &NodeResult, warnings: Vec<String>) -> Self {
        let mut figures = Self::new(result.duration_secs, &result.tally);
        figures.saturation = match result.is_partial {
            true => SaturationSection::of_window(&result.saturation),
            false => SaturationSection::of(&result.saturation),
        };
        if result.is_partial {
            // Those that were abandoned are among them.
            figures.totals.unanswered = None;
            // That is counted, unlike the rest of the section.
            let wait = result.tally.counts.connection_wait_mean_ns();
            figures.saturation.connection_wait_mean_ms = ms(wait);
        }
        figures.warnings = warnings;
        figures
    }
}

impl Packets {
    /// `None` if nothing has to do with datagrams.
    pub fn new(packets: &PacketCounterDeltas) -> Option<Self> {
        (*packets != PacketCounterDeltas::default()).then(|| Self {
            sent: packets.sent,
            received: packets.received,
            lost: packets.lost,
            given_up: packets.given_up,
            surplus: packets.surplus,
            loss_ratio: packets.loss(),
        })
    }

    pub fn counters(&self) -> PacketCounterDeltas {
        PacketCounterDeltas {
            sent: self.sent,
            received: self.received,
            lost: self.lost,
            given_up: self.given_up,
            surplus: self.surplus,
        }
    }
}

/// What one of several nodes says about itself.
pub(crate) struct Part<'a> {
    pub section: &'a SaturationSection,
    /// What counts for a mean of the requests.
    pub requests: u64,
    /// And for one of the successful ones.
    pub successful: u64,
    pub dropped: u64,
    /// `None` if it is not known.
    pub workers: Option<u64>,
}

impl SaturationSection {
    /// Whether requests waited for connections, or gave up, and mattered. That alone does
    /// not say who is at fault.
    pub fn has_too_few_connections(&self) -> bool {
        self.client_signals
            .contains(&ClientSignal::TooFewConnections)
    }

    pub fn of(info: &SaturationInfo) -> Self {
        let ms = |ns: u64| Some(ns as f64 / 1e6);
        Self {
            assessment: Some(info.assessment),
            client_signals: info.client_signals.clone(),
            server_signals: Some(info.server_signals.clone()),
            backpressure_ratio: Some(info.backpressure_ratio),
            workers_behind: info.workers_behind,
            only_some_workers_behind: info.workers_behind.map(|_| info.only_some_workers_behind),
            worst_workers: Some(info.worst_workers.clone()),
            timer_delay_mean_ms: ms(info.timer_delay_mean_ns),
            timer_delay_max_ms: ms(info.timer_delay_max_ns),
            worker_delay_mean_ms: ms(info.worker_delay_mean_ns),
            worker_delay_max_ms: ms(info.worker_delay_max_ns),
            task_delay_mean_ms: ms(info.task_delay_mean_ns),
            task_delay_max_ms: ms(info.task_delay_max_ns),
            scheduling_delay_mean_ms: ms(info.scheduling_delay_mean_ns),
            scheduling_delay_max_ms: ms(info.scheduling_delay_max_ns),
            delayed_request_ratio: Some(info.delayed_request_ratio),
            connection_wait_mean_ms: ms(info.connection_wait_mean_ns),
            connection_wait_max_ms: ms(info.connection_wait_max_ns),
            connection_wait_ratio: Some(info.connection_wait_ratio),
            service_time_usual_ms: info.service_time_usual_ns.and_then(ms),
            service_time_mean_ms: info.service_time_mean_ns.and_then(ms),
            handout_lead_mean_ms: info.handout_lead_mean_ns.and_then(ms),
            spin_ratio: Some(info.spin_ratio),
            rate_achievement_ratio: Some(info.rate_achievement),
            cpu_affinity_ratio: info.cpu_affinity_ratio,
            tcp_rtt_mean_ms: info.tcp_rtt_mean_ms,
            tcp_rtt_max_ms: info.tcp_rtt_max_ms,
            tcp_retransmit_ratio: info.tcp_retransmit_ratio,
        }
    }

    /// Of a whole test on these agents.
    pub fn of_agents(agents: &[AgentSection]) -> Self {
        let parts = agents.iter().map(|agent| Part {
            section: &agent.figures.saturation,
            requests: agent.figures.totals.total_requests,
            successful: agent.figures.totals.successful(),
            dropped: agent.figures.totals.backpressure_drops.unwrap_or(0),
            workers: agent.workers,
        });
        Self::merged(&parts.collect::<Vec<_>>())
    }

    /// The numbers of a window say little about the whole test, but what is wrong is
    /// worth knowing.
    fn of_window(info: &SaturationInfo) -> Self {
        Self {
            assessment: Some(info.assessment),
            client_signals: info.client_signals.clone(),
            ..Default::default()
        }
    }

    /// Of several nodes together. The section of a single one stays as it is. Otherwise,
    /// what cannot be calculated from theirs is `None`. A node that does not know
    /// something is left out of it.
    pub(crate) fn merged(parts: &[Part]) -> Self {
        if let [only] = parts {
            return only.section.clone();
        }
        let sections = || parts.iter().map(|part| part.section);
        // `f64::max` and so on are commutative, so the order of the nodes does not matter.
        let max = |of: fn(&Self) -> Option<f64>| sections().filter_map(of).reduce(f64::max);
        let mean = |of: fn(&Self) -> Option<f64>, weight: fn(&Part) -> Option<f64>| {
            let known = parts
                .iter()
                .filter_map(|part| Some((of(part.section)?, weight(part)?)));
            let (sum, weights) = known.fold((0.0, 0.0), |(sum, weights), (value, weight)| {
                (sum + value * weight, weights + weight)
            });
            match weights > 0.0 {
                true => Some(sum / weights),
                // Without any requests, there is no delay either.
                false => max(of),
            }
        };
        let by_requests = |of| mean(of, |part| Some(part.requests as f64));
        let by_successful = |of| mean(of, |part| Some(part.successful as f64));

        let mut client_signals = Vec::new();
        let mut server_signals: Option<Vec<ServerSignal>> = None;
        for section in sections() {
            for &signal in &section.client_signals {
                if !client_signals.contains(&signal) {
                    client_signals.push(signal);
                }
            }
            if let Some(signals) = &section.server_signals {
                let all = server_signals.get_or_insert_default();
                for &signal in signals {
                    if !all.contains(&signal) {
                        all.push(signal);
                    }
                }
            }
        }
        let behind = || sections().filter_map(|s| s.workers_behind);
        // Nodes that are short of capacity in another way say nothing about the cause of
        // the drops.
        let mut too_busy =
            sections().filter(|s| s.client_signals.contains(&ClientSignal::Backpressure));
        let only_some = client_signals.contains(&ClientSignal::Backpressure)
            && too_busy.all(|s| s.only_some_workers_behind == Some(true));
        Self {
            assessment: sections()
                .filter_map(|s| s.assessment)
                .reduce(SaturationAssessment::combined_with),
            backpressure_ratio: backpressure_ratio(parts),
            workers_behind: behind().next().map(|_| behind().sum()),
            only_some_workers_behind: behind().next().map(|_| only_some),
            worst_workers: None,
            timer_delay_mean_ms: by_requests(|s| s.timer_delay_mean_ms),
            timer_delay_max_ms: max(|s| s.timer_delay_max_ms),
            worker_delay_mean_ms: by_requests(|s| s.worker_delay_mean_ms),
            worker_delay_max_ms: max(|s| s.worker_delay_max_ms),
            task_delay_mean_ms: by_requests(|s| s.task_delay_mean_ms),
            task_delay_max_ms: max(|s| s.task_delay_max_ms),
            scheduling_delay_mean_ms: by_requests(|s| s.scheduling_delay_mean_ms),
            scheduling_delay_max_ms: max(|s| s.scheduling_delay_max_ms),
            delayed_request_ratio: by_requests(|s| s.delayed_request_ratio),
            connection_wait_mean_ms: by_requests(|s| s.connection_wait_mean_ms),
            connection_wait_max_ms: max(|s| s.connection_wait_max_ms),
            connection_wait_ratio: by_requests(|s| s.connection_wait_ratio),
            // Not the lowest: an agent far from the target would make the mean look as if
            // the target had been slower than usual.
            service_time_usual_ms: by_successful(|s| s.service_time_usual_ms),
            service_time_mean_ms: by_successful(|s| s.service_time_mean_ms),
            handout_lead_mean_ms: by_requests(|s| s.handout_lead_mean_ms),
            spin_ratio: mean(|s| s.spin_ratio, |part| Some(part.workers? as f64)),
            rate_achievement_ratio: rate_achievement(parts),
            tcp_rtt_max_ms: max(|s| s.tcp_rtt_max_ms),
            // How many samples they are from is not known.
            cpu_affinity_ratio: None,
            tcp_rtt_mean_ms: None,
            tcp_retransmit_ratio: None,
            client_signals,
            server_signals,
        }
    }
}

fn backpressure_ratio(parts: &[Part]) -> Option<f64> {
    let known = parts
        .iter()
        .filter_map(|part| Some((part, part.section.backpressure_ratio?)));
    let mut sum = None;
    for (part, ratio) in known {
        let (dropped, due) = sum.get_or_insert((0.0, 0.0));
        *dropped += part.dropped as f64;
        *due += match ratio > 0.0 {
            true => part.dropped as f64 / ratio,
            false => part.requests as f64,
        };
    }
    sum.map(|(dropped, due): (f64, f64)| match due > 0.0 {
        true => dropped / due,
        false => 0.0,
    })
}

fn rate_achievement(parts: &[Part]) -> Option<f64> {
    let (mut requests, mut due) = (0.0, 0.0);
    let known = parts
        .iter()
        .filter_map(|part| Some((part.requests as f64, part.section.rate_achievement_ratio?)));
    let known: Vec<_> = known.collect();
    for &(completed, ratio) in &known {
        if ratio > 0.0 {
            requests += completed;
            due += completed / ratio;
        } else if known.iter().any(|(_, ratio)| *ratio > 0.0) {
            // There is no telling how many it should have completed.
            return None;
        }
    }
    match due > 0.0 {
        true => Some(requests / due),
        // Nothing was completed: all have the same ratio, or no requests were due.
        false => known.into_iter().map(|(_, ratio)| ratio).reduce(f64::min),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn near(actual: Option<f64>, expected: f64) {
        assert!(
            actual.is_some_and(|actual| (actual - expected).abs() < 1e-9),
            "{actual:?}, not {expected}"
        );
    }

    #[test]
    fn values_of_nodes_are_weighted_by_what_they_are_about() {
        let section = |mean, max, spin, achieved, dropped| SaturationSection {
            worker_delay_mean_ms: Some(mean),
            worker_delay_max_ms: Some(max),
            spin_ratio: Some(spin),
            rate_achievement_ratio: Some(achieved),
            backpressure_ratio: Some(dropped),
            tcp_rtt_mean_ms: Some(1.0),
            tcp_rtt_max_ms: Some(max),
            ..Default::default()
        };
        let a = section(1.0, 9.0, 0.5, 1.0, 0.0);
        let b = section(4.0, 5.0, 0.2, 0.5, 0.25);
        let unknown = SaturationSection::default();
        let part = |section, requests, dropped, workers| Part {
            section,
            requests,
            successful: requests,
            dropped,
            workers,
        };
        let parts = [
            part(&a, 200, 0, Some(1)),
            part(&b, 100, 50, Some(2)),
            part(&unknown, 1000, 7, None),
        ];
        let all = SaturationSection::merged(&parts);
        near(all.worker_delay_mean_ms, 2.0);
        near(all.worker_delay_max_ms, 9.0);
        near(all.spin_ratio, 0.3);
        // 300 of 200 + 200.
        near(all.rate_achievement_ratio, 0.75);
        // 50 of 200 + 200.
        near(all.backpressure_ratio, 0.125);
        near(all.tcp_rtt_max_ms, 9.0);
        assert_eq!(all.tcp_rtt_mean_ms, None);
        assert_eq!(all.task_delay_mean_ms, None);
        assert_eq!((all.assessment, all.server_signals), (None, None));

        assert_eq!(SaturationSection::merged(&parts[..1]), a);
        assert_eq!(SaturationSection::merged(&[]), unknown);

        // Nothing was completed in this window.
        let idle = section(0.0, 0.0, 0.1, 0.0, 0.0);
        let idle = || part(&idle, 0, 0, Some(1));
        let all = SaturationSection::merged(&[idle(), idle()]);
        near(all.worker_delay_mean_ms, 0.0);
        near(all.rate_achievement_ratio, 0.0);
        near(all.backpressure_ratio, 0.0);
        let one = SaturationSection::merged(&[idle(), part(&a, 200, 0, Some(1))]);
        assert_eq!(one.rate_achievement_ratio, None);
    }

    #[test]
    fn waits_and_service_times_of_nodes_are_put_together() {
        let node = |wait, max, ratio, usual, mean| SaturationSection {
            connection_wait_mean_ms: Some(wait),
            connection_wait_max_ms: Some(max),
            connection_wait_ratio: Some(ratio),
            service_time_usual_ms: usual,
            service_time_mean_ms: mean,
            ..Default::default()
        };
        // The way of `b` to the target is longer, but the target is as fast as usual.
        let a = node(3.0, 9.0, 0.5, Some(10.0), Some(10.0));
        let b = node(0.0, 1.0, 0.0, Some(50.0), Some(50.0));
        let nothing_succeeded = node(6.0, 20.0, 1.0, Some(500.0), None);
        let part = |section, requests, successful| Part {
            section,
            requests,
            successful,
            dropped: 0,
            workers: Some(1),
        };
        let parts = [
            part(&a, 100, 30),
            part(&b, 300, 10),
            part(&nothing_succeeded, 100, 0),
        ];
        let all = SaturationSection::merged(&parts);
        near(all.connection_wait_mean_ms, 900.0 / 500.0);
        near(all.connection_wait_max_ms, 20.0);
        near(all.connection_wait_ratio, 150.0 / 500.0);
        near(all.service_time_usual_ms, 20.0);
        near(all.service_time_mean_ms, 20.0);
    }

    #[test]
    fn nodes_together_have_what_was_noticed_about_any() {
        use SaturationAssessment::*;
        let node = |client: &[ClientSignal], server: &[ServerSignal]| {
            SaturationSection::of(&SaturationInfo {
                assessment: SaturationAssessment::from_signals(client, server),
                client_signals: client.into(),
                server_signals: server.into(),
                ..Default::default()
            })
        };
        let waits = || node(&[ClientSignal::TooFewConnections], &[]);
        let late = || node(&[ClientSignal::LateStarts], &[]);
        let errors = || node(&[], &[ServerSignal::Errors]);
        for (nodes, assessment, too_few) in [
            ([late(), late()], ClientSaturated, false),
            ([waits(), waits()], WaitedForConnections, true),
            ([waits(), late()], ClientSaturated, true),
            ([errors(), waits()], ServerSaturated, true),
            ([errors(), late()], BothSaturated, false),
        ] {
            let parts = nodes.each_ref().map(|section| Part {
                section,
                requests: 1,
                successful: 1,
                dropped: 0,
                workers: Some(1),
            });
            let all = SaturationSection::merged(&parts);
            assert_eq!(all.assessment, Some(assessment));
            assert_eq!(all.has_too_few_connections(), too_few, "{assessment:?}");
        }
    }

    #[test]
    fn single_workers_are_only_to_blame_if_all_others_keep_up() {
        use ClientSignal::*;
        let node = |signals: &[ClientSignal], behind| SaturationSection {
            client_signals: signals.into(),
            workers_behind: Some(behind),
            only_some_workers_behind: Some(behind == 1),
            ..Default::default()
        };
        let merged = |sections: &[SaturationSection]| {
            let parts = sections.iter().map(|section| Part {
                section,
                requests: 1,
                successful: 1,
                dropped: 0,
                workers: Some(1),
            });
            let all = SaturationSection::merged(&parts.collect::<Vec<_>>());
            (all.workers_behind, all.only_some_workers_behind)
        };
        let dropping = |behind| node(&[Backpressure], behind);
        let late = || node(&[LateStarts], 0);
        assert_eq!(merged(&[dropping(1), dropping(1)]), (Some(2), Some(true)));
        assert_eq!(merged(&[dropping(1), dropping(0)]), (Some(1), Some(false)));
        // One that drops nothing does not matter for the cause of the drops.
        assert_eq!(merged(&[dropping(1), late()]), (Some(1), Some(true)));
        // Without the signal, there are no drops to speak of.
        let few = node(&[LateStarts], 1);
        assert_eq!(merged(&[few, late()]), (Some(1), Some(false)));
        let unknown = SaturationSection::default;
        assert_eq!(merged(&[unknown(), unknown()]), (None, None));
        assert_eq!(merged(&[unknown(), late()]), (Some(0), Some(false)));
    }

    #[test]
    fn the_longest_latency_is_not_a_percentile() {
        let mut tally = Tally::default();
        let latencies = &mut tally.histograms;
        for times in [&mut latencies.response_time, &mut latencies.service_time] {
            times.record_n(1_000_000, 999).unwrap();
            times.record(3_000_000).unwrap();
        }
        let figures = Figures::new(1.0, &tally);
        for (p99, max) in [
            (figures.latency_p99_ms, figures.latency_max_ms),
            (figures.service_time_p99_ms, figures.service_time_max_ms),
        ] {
            assert!((p99.unwrap() - 1.0).abs() < 0.01, "{p99:?}");
            assert!((max.unwrap() - 3.0).abs() < 0.01, "{max:?}");
        }
    }

    #[test]
    fn every_kind_of_failure_has_its_own_count() {
        let counts = Counts {
            requests: 100,
            // 5 more than all that is known.
            errors: 15,
            rejected: 1,
            not_connected: 2,
            timeouts: 3,
            client_errors: 4,
            generator_errors: 6,
            ..Default::default()
        };
        let tally = Tally {
            counts,
            ..Default::default()
        };
        let totals = Figures::new(1.0, &tally).totals;
        for (kind, count) in [
            (FailureKind::Rejected, 1),
            (FailureKind::NotConnected, 2),
            (FailureKind::TimedOut, 3),
            (FailureKind::ClientError, 4),
            (FailureKind::Broken, 5),
            (FailureKind::GeneratorError, 6),
        ] {
            assert_eq!(totals.failed(kind), Some(count), "{kind:?}");
            assert_eq!(kind.count(&counts), count, "{kind:?}");
        }
    }

    /// The paths of the fields in `schema` that `sample` does not show: those that are
    /// left out, and structures of which there is no example.
    fn not_shown(schemas: &Value, schema: &Value, sample: &Value, path: &str) -> Vec<String> {
        if let Some(name) = schema["$ref"].as_str() {
            let name = name.rsplit('/').next().unwrap();
            let schema = &schemas[name];
            assert!(schema.is_object(), "{name} is not known");
            return not_shown(schemas, schema, sample, path);
        }
        let mut found = Vec::new();
        // A flattened structure is one of `allOf`, and one that can be `null` of `oneOf`.
        for parts in ["allOf", "oneOf"] {
            for part in schema[parts].as_array().into_iter().flatten() {
                found.extend(not_shown(schemas, part, sample, path));
            }
        }
        for (name, schema) in schema["properties"].as_object().into_iter().flatten() {
            let path = format!("{path}.{name}");
            match sample.get(name) {
                Some(sample) => found.extend(not_shown(schemas, schema, sample, &path)),
                None => found.push(path),
            }
        }
        if schema["items"].is_object() {
            let first = sample.get(0).unwrap_or(&Value::Null);
            found.extend(not_shown(
                schemas,
                &schema["items"],
                first,
                &format!("{path}[]"),
            ));
        }
        found
    }

    /// Everything that can be in a result and in the live view, as a guard against changes
    /// that nobody intends. After others, delete the file and run this test.
    #[test]
    fn the_form_is_known() {
        const ELSEWHERE: &str = "\
            If this is what you want, delete form.json and run this test again. A field also \
            belongs, or is said not to belong, in: the report for people (report.rs in \
            netanvil-cli), the metrics (prometheus.rs), the live view that the dashboard \
            shows (watch.rs), and man/netanvil-cli.1.scd if its name does not say \
            everything. If one was removed or renamed, or means something else, raise \
            FORMAT_VERSION and add it to docs/migration.md.";
        use crate::live::{AgentWindow, LiveAgent, LiveView, Window};
        use netanvil_types::{HeaderValues, Judgement, MetricsSummary};
        let mut tally = Tally {
            counts: Counts {
                requests: 10,
                errors: 1,
                rejected: 1,
                bytes_sent: 1000,
                bytes_received: 2000,
                connection_wait_ns: 40_000_000,
                ..Default::default()
            },
            abandoned_requests: Some(1),
            packets: PacketCounterDeltas {
                sent: 10,
                received: 9,
                lost: 1,
                ..Default::default()
            },
            latency_overflow_count: Some(0),
            stuck_threads: Some(0),
            ..Default::default()
        };
        tally.counts.fast_open.accepted = 1;
        let values = HeaderValues {
            values: [("200".into(), 9)].into(),
            other: 0,
        };
        tally.header_counts = [("x-status".into(), values)].into();
        tally
            .first_errors
            .add(FailureKind::Rejected, 1.0, "status 503");
        let histograms = &mut tally.histograms;
        histograms.response_time.record(3_000_000).unwrap();
        histograms.service_time.record(2_000_000).unwrap();
        let result = NodeResult {
            duration_secs: 2.0,
            tally,
            saturation: SaturationInfo {
                service_time_usual_ns: Some(1_000_000),
                service_time_mean_ns: Some(2_000_000),
                client_signals: vec![ClientSignal::Backpressure],
                server_signals: vec![ServerSignal::Errors],
                workers_behind: Some(1),
                worst_workers: vec![WorkerDrops {
                    worker: 0,
                    cpu: Some(1),
                    requests_due: 6,
                    backpressure_drops: 2,
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let agent = AgentSection {
            id: "a".into(),
            addr: Some("localhost:9090".into()),
            certificate: Some("agent-1".into()),
            status: "failed".into(),
            error: Some("no answer".into()),
            target_rps: 5.0,
            workers: Some(1),
            figures: Figures::of_node(&result, vec!["few ports".into()]),
        };
        let mut document = ResultDocument::of_agents(2.0, &result.tally, vec![agent]);
        document.error = Some("1 of 1 agents failed".into());
        // No result has these together with agents and a verdict.
        document.figures.warnings = vec!["few ports".into()];
        document.notes = vec!["somebody held the rate".into()];
        document.verdict = Some(Verdict {
            passed: false,
            criteria: vec![Judgement {
                criterion: "latency-p99 < 200".parse().unwrap(),
                actual: None,
                met: false,
                unanswered: Some(1),
                reason: Some("no value".into()),
            }],
            failures: Default::default(),
            notes: vec!["1 request got no answer".into()],
        });
        let live = LiveView {
            totals: document.figures.totals.clone(),
            window: Some(Window::new(
                &MetricsSummary::default(),
                3,
                100,
                document.figures.saturation.clone(),
            )),
            agents: Some(vec![LiveAgent {
                id: "a".into(),
                window: Some(AgentWindow::default()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        // Of what an agent has reported, but not completed, only some is known.
        let partial = NodeResult {
            is_partial: true,
            ..result
        };
        let partial = Figures::of_node(&partial, Vec::new());
        assert_eq!(partial.totals.unanswered, None);
        assert_eq!(partial.totals.total_requests, 10);
        let wait = partial.saturation.connection_wait_mean_ms;
        assert_eq!(
            (wait, partial.saturation.connection_wait_max_ms),
            (Some(4.0), None)
        );
        let all = serde_json::json!({
            "result": document,
            "no result": NoResult::new("the target is missing"),
            "live view": live,
        });

        #[derive(utoipa::OpenApi)]
        #[openapi(components(schemas(ResultDocument, NoResult, LiveView)))]
        struct Documents;
        let api = <Documents as utoipa::OpenApi>::openapi();
        let schemas = &serde_json::to_value(api).unwrap()["components"]["schemas"];
        for (name, schema) in [
            ("result", "ResultDocument"),
            ("no result", "NoResult"),
            ("live view", "LiveView"),
        ] {
            let missing = not_shown(schemas, &schemas[schema], &all[name], name);
            assert!(
                missing.is_empty(),
                "the example above lacks {missing:?}: give them a value there. {ELSEWHERE}"
            );
        }

        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/form.json");
        if !std::path::Path::new(path).exists() {
            let text = serde_json::to_string_pretty(&all).unwrap() + "\n";
            std::fs::write(path, text).unwrap();
            panic!("{path} is new");
        }
        let known: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for (name, expected) in known.as_object().unwrap() {
            assert_eq!(&all[name], expected, "{name} has another form. {ELSEWHERE}");
        }
    }
}
