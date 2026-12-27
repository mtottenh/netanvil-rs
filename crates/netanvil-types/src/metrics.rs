use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use crate::counts::{Counts, HeaderCounts, SignalValues};
use crate::failure::FirstErrors;

/// Per-core metrics snapshot. Sent from worker to coordinator.
/// Contains an HDR histogram and counters for a time window.
///
/// `Histogram<u64>` is `Send`, so snapshots cross flume channels
/// without serialisation.  V2 encoding is only needed when histograms
/// must travel over the network (distributed coordinator).
#[derive(Debug, Clone)]
pub struct MetricsSnapshot {
    /// Response times in nanoseconds: from the intended send time to completion.
    /// Includes all client-side delay, so it is free of coordinated omission.
    /// One sample per successful request; failures are only counted.
    pub latency_histogram: Histogram<u64>,
    /// Service times in nanoseconds: from the start of execution to completion,
    /// without the wait for a connection. Same requests as `latency_histogram`,
    /// without what they waited inside the client.
    pub service_time_histogram: Histogram<u64>,
    /// Response times beyond the histogram range. They are recorded as the
    /// largest trackable value, so percentiles that reach it are lower bounds.
    pub latency_overflow_count: u64,
    /// What became of the requests that completed in this window.
    pub counts: Counts,
    /// Why requests failed in this window.
    pub first_errors: FirstErrors<Instant>,
    /// Window start time
    pub window_start: Instant,
    /// Window end time
    pub window_end: Instant,
    // Decomposed scheduling delay components (all nanoseconds).
    // See `ExecutionResult::delays` for the three parts.
    pub timer_delay_sum_ns: u64,
    pub timer_delay_max_ns: u64,
    pub worker_delay_sum_ns: u64,
    pub worker_delay_max_ns: u64,
    pub task_delay_sum_ns: u64,
    pub task_delay_max_ns: u64,
    // From the due time to the start of execution: the sum of the three parts.
    pub total_delay_sum_ns: u64,
    pub total_delay_max_ns: u64,
    /// Number of requests with total scheduling delay > 1ms.
    pub total_delay_count_over_1ms: u64,
    /// How long requests waited for a connection, apart from the sum, which is
    /// one of the `counts`.
    pub connection_waits: ConnectionWaits,
    /// How long before they were due the requests were handed to the worker.
    pub handout_lead_sum_ns: u64,
    /// How long the worker polled while it waited for a due time.
    pub spin_ns: u64,
    /// How long the worker was there in this window.
    pub worker_ns: u64,
    /// When the worker started its latest request of this window.
    pub last_start: Option<Instant>,
    /// Distributions of the tracked response headers (e.g., X-Cache hit/miss).
    pub header_counts: HeaderCounts,
    /// HDR histogram of response sizes (bytes).
    pub response_size_histogram: Histogram<u64>,
    /// Numeric values extracted from response headers this window, by signal
    /// name.
    pub response_signals: std::collections::HashMap<String, SignalValues<Instant>>,
    /// CPU affinity hits: sampled reads where RX CPU matches worker CPU.
    pub cpu_affinity_hits: u64,
    /// CPU affinity misses: sampled reads where RX CPU differs from worker CPU.
    pub cpu_affinity_misses: u64,
    /// CPU affinity unknown: sampled reads where SO_INCOMING_CPU was unavailable.
    pub cpu_affinity_unknown: u64,
    /// TCP RTT sum in microseconds (for mean calculation).
    pub tcp_rtt_sum_us: u64,
    /// Number of TCP RTT observations.
    pub tcp_rtt_count: u64,
    /// Maximum TCP RTT observed in microseconds.
    pub tcp_rtt_max_us: u64,
    /// TCP segments sent, and those of them that were retransmissions, up to
    /// the latest observation of each connection.
    pub tcp_segments_sent: u64,
    pub tcp_retransmits: u64,
    /// Protocol-level messages sent this window (datagrams, transactions, queries).
    /// Distinct from `total_requests` which counts completed request/response cycles.
    pub packets_sent: u64,
    /// Protocol-level responses received this window.
    pub packets_received: u64,
    /// Protocol-level messages declared lost (sent but no response observed
    /// within the tracking window).
    pub packets_lost: u64,
    /// Protocol-level messages the client stopped waiting for too early to
    /// tell whether a response would have come.
    pub packets_given_up: u64,
    /// Protocol-level responses more than there were messages.
    pub packets_surplus: u64,
    /// Current in-flight request count at snapshot time.
    pub in_flight_count: u64,
    /// The connections at the same time. `None` if the executor does not know.
    pub connections: Option<ConnectionUse>,
    /// Per-core in-flight capacity (0 = unlimited).
    pub in_flight_capacity: u64,
    /// Dispatched requests without an outcome when the worker exited. Only set
    /// in a worker's final snapshot.
    pub abandoned_requests: u64,
    /// Whether this covers requests scheduled during the warmup, which do not
    /// belong to the results.
    pub warmup: bool,
}

impl MetricsSnapshot {
    /// Empty all histograms, keeping their buffers, so that the snapshot can be
    /// handed back through `MetricsCollector::recycle`.
    pub fn clear_histograms(&mut self) {
        for histogram in [
            &mut self.latency_histogram,
            &mut self.service_time_histogram,
            &mut self.response_size_histogram,
        ] {
            // That writes to all counters.
            if !histogram.is_empty() {
                histogram.reset();
            }
        }
    }
}

/// The waits for a connection compared to what the target took. Contains all
/// requests, also those that failed or were given up while they waited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnectionWaits {
    pub max_ns: u64,
    /// Requests that waited for longer than the target then took.
    pub longer_than_service: u64,
    /// What the target took for all requests together.
    pub service_sum_ns: u64,
}

impl ConnectionWaits {
    pub fn add(&mut self, wait_ns: u64, service_ns: u64) {
        self.merge(&Self {
            max_ns: wait_ns,
            longer_than_service: u64::from(wait_ns > service_ns),
            service_sum_ns: service_ns,
        });
    }

    pub fn merge(&mut self, other: &Self) {
        self.max_ns = self.max_ns.max(other.max_ns);
        self.longer_than_service += other.longer_than_service;
        self.service_sum_ns = self.service_sum_ns.saturating_add(other.service_sum_ns);
    }
}

/// How the connections of an executor are used at one moment, or its sockets if
/// each request needs one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConnectionUse {
    /// Those that exist or are being opened.
    pub open: u64,
    /// Requests that wait for one of a limited number. They count as in flight,
    /// but are not sent yet.
    pub waiting: u64,
    /// They would wait with any `--max-connections`, because the limit on open
    /// files allows no more. For several executors, this is so wherever
    /// requests wait.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub at_file_limit: bool,
    /// More requests may wait for a stream of an HTTP/2 connection, and nobody
    /// knows how many.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_streams: bool,
}

impl std::ops::AddAssign for ConnectionUse {
    fn add_assign(&mut self, other: Self) {
        self.has_streams |= other.has_streams;
        let has_room = |one: &Self| one.waiting > 0 && !one.at_file_limit;
        self.at_file_limit =
            (self.at_file_limit || other.at_file_limit) && !has_room(self) && !has_room(&other);
        self.open = self.open.saturating_add(other.open);
        self.waiting = self.waiting.saturating_add(other.waiting);
    }
}

impl std::iter::Sum for ConnectionUse {
    fn sum<I: Iterator<Item = Self>>(all: I) -> Self {
        all.fold(Self::default(), |mut sum, one| {
            sum += one;
            sum
        })
    }
}

/// Protocol-level packet counter deltas for a metrics window.
///
/// Returned by [`PacketCounterSource::take_packet_deltas()`](crate::PacketCounterSource::take_packet_deltas)
/// for protocols
/// that track packet-level statistics (UDP loss, TCP retransmits, etc.).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PacketCounterDeltas {
    pub sent: u64,
    pub received: u64,
    pub lost: u64,
    /// The client stopped waiting too early to tell whether these are lost.
    pub given_up: u64,
    /// Replies that arrived in addition to the one that was expected, where it
    /// is not possible to tell which is which. Others may have been taken for
    /// the reply to a message that was really lost. Those are not noticed, so
    /// their number is not known.
    pub surplus: u64,
}

impl PacketCounterDeltas {
    /// The fraction of messages that got no response, among those that were
    /// answered, lost or given up. `None` if there are none, as in tests of
    /// other protocols.
    pub fn loss(&self) -> Option<LossRange> {
        let ended = self.received + self.lost + self.given_up;
        let share = |n: u64| n as f64 / ended as f64;
        (ended > 0).then(|| LossRange {
            min: share(self.lost),
            max: share(self.lost + self.given_up + self.surplus.min(self.received)),
        })
    }

    /// [`loss`](Self::loss) for people, with the numbers it is based on.
    pub fn describe_loss(&self) -> Option<String> {
        let loss = self.loss()?;
        let ended = self.received + self.lost + self.given_up;
        let mut text = format!("{loss} ({} of {ended} datagrams got no reply", self.lost);
        if self.given_up > 0 {
            text += &format!("; gave up early on {}", self.given_up);
        }
        if self.surplus > 0 {
            text += &format!("; {} surplus replies may hide more", self.surplus);
        }
        Some(text + ")")
    }
}

impl std::ops::AddAssign for PacketCounterDeltas {
    fn add_assign(&mut self, other: Self) {
        self.sent += other.sent;
        self.received += other.received;
        self.lost += other.lost;
        self.given_up += other.given_up;
        self.surplus += other.surplus;
    }
}

/// Bounds of a packet loss ratio. They differ if the client gave up on
/// messages that may or may not have been answered later. If it got more
/// replies than it can attribute, the upper one is only an estimate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LossRange {
    /// If all messages that were given up would have been answered, and every
    /// reply was to the message it was attributed to.
    pub min: f64,
    /// If none of them would, and as many lost messages went unnoticed as there
    /// were surplus replies. It can be even more.
    pub max: f64,
}

impl std::fmt::Display for LossRange {
    /// As a percentage, or two if they do not round to the same number.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let percent = |ratio: f64| format!("{:.2}%", ratio * 100.0);
        let (min, max) = (percent(self.min), percent(self.max));
        if min == max {
            write!(f, "{min}")
        } else {
            write!(f, "{min} to {max}")
        }
    }
}

/// Snapshot of TCP health counters for a metrics window.
#[derive(Debug, Clone, Copy, Default)]
pub struct TcpHealthSnapshot {
    pub rtt_sum_us: u64,
    pub rtt_count: u64,
    pub rtt_max_us: u64,
    pub segments_sent: u64,
    pub retransmits: u64,
}

/// Percentiles in nanoseconds. If one is a request without an answer, it is the
/// slowest that has one, as a lower bound. `None` if nothing was answered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct LatencyPercentiles {
    pub p50_ns: Option<u64>,
    pub p90_ns: Option<u64>,
    pub p99_ns: Option<u64>,
}

/// Derived metrics summary for the RateController, for one control window.
///
/// Values that a window may not contain are `Option`s: `None` means "not
/// measured", which a controller must never read as zero.
///
/// This type lives in netanvil-types so RateController doesn't depend on
/// hdrhistogram. The coordinator computes this from AggregateMetrics
/// (which lives in netanvil-metrics).
///
/// The `latency_*` fields hold response times, measured from the intended send
/// time. When the client itself is saturated they rise even if the target is
/// fast. Controllers use them on purpose: more load than the client can send on
/// schedule cannot be measured, so backing off is right, whereas service times
/// would look healthy and invite an increase. `SaturationInfo` tells the two
/// causes apart, and `service_time_*` shows the target on its own.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MetricsSummary {
    /// Requests that completed (successfully or not) in this window. This is
    /// the sample count behind the counters of failures: when it is 0 they
    /// carry no information.
    pub total_requests: u64,
    pub total_errors: u64,
    /// Fraction of completed requests that failed. `None` if none completed.
    pub error_rate: Option<f64>,
    pub request_rate: f64,
    /// Latency percentiles of the successful requests. `None` if there were
    /// none in the window. This is what a test reports. Do not compare it with a
    /// limit, for which there is `latency_of_all`.
    pub latency_p50_ns: Option<u64>,
    pub latency_p90_ns: Option<u64>,
    pub latency_p99_ns: Option<u64>,
    /// Latency percentiles of all requests that were answered or waited in vain,
    /// see [`Waited`](crate::Waited). If one lies among the latter, it is the
    /// slowest answer.
    pub latency_of_all: LatencyPercentiles,
    /// Service time percentiles: latency without client-side delay.
    pub service_time_p50_ns: Option<u64>,
    pub service_time_p90_ns: Option<u64>,
    pub service_time_p99_ns: Option<u64>,
    /// Window duration in milliseconds (serialized from `Duration`).
    #[serde(serialize_with = "serialize_duration_ms")]
    pub window_duration: Duration,
    /// Total bytes sent during this window.
    pub bytes_sent: u64,
    /// Total bytes received during this window.
    pub bytes_received: u64,
    /// Send throughput in bytes per second. `None` if it is not measured.
    pub throughput_send_bps: Option<f64>,
    /// Receive throughput in bytes per second. `None` if it is not measured.
    pub throughput_recv_bps: Option<f64>,
    /// External signals from the system under test.
    /// E.g. `[("load", 82.5)]` from a server-reported load metric.
    /// Injected by the coordinator from an external source (HTTP poll, push, etc.).
    pub external_signals: Vec<(String, f64)>,
    /// Requests that completed due to timeout in this window. Part of
    /// `unanswered_count`.
    pub timeout_count: u64,
    /// Requests that waited, or were sent, and got no answer: timeouts, broken
    /// exchanges, and those that the client gave up for lack of connections.
    /// Part of `total_errors`.
    pub unanswered_count: u64,
    /// Requests that failed inside the client, also after waiting for a connection.
    /// Part of `total_errors`.
    pub client_errors: u64,
    /// Requests that failed in the client without involving the target. Part of
    /// `client_errors`.
    pub not_issued_count: u64,
    /// Requests that could not be generated in this window. They are part of
    /// neither `total_requests` nor `error_rate`.
    pub generator_errors: u64,
    /// Requests declined by the per-core in-flight limit this window.
    pub in_flight_drops: u64,
    /// Requests outstanding at the end of the window, `None` if unknown.
    /// Tells an idle target from one that has stopped answering.
    pub in_flight: Option<u64>,
}

impl MetricsSummary {
    /// See [`Counts::requests_without_client_errors`](crate::Counts::requests_without_client_errors).
    pub fn requests_without_client_errors(&self) -> u64 {
        crate::counts::without_client_errors(self.total_requests, self.client_errors)
    }
}

fn serialize_duration_ms<S: serde::Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_f64(d.as_secs_f64() * 1000.0)
}

/// Output of a RateController: new target rate.
#[derive(Debug, Clone)]
pub struct RateDecision {
    pub target_rps: f64,
}

/// Client-side saturation assessment.
///
/// Distinguishes between client bottleneck (can't generate fast enough),
/// server bottleneck (can't handle the load), or both.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SaturationInfo {
    /// Requests the timer thread dropped this window (fire channel full).
    pub backpressure_drops: u64,
    /// Fraction of total attempted dispatches that were dropped (0.0-1.0).
    pub backpressure_ratio: f64,
    /// Number of workers that did not take more than 1% of the requests that were
    /// due for them, and more than twice as large a part as the median worker, but
    /// at least 30. 0 if the drops are spread evenly: then no worker is special.
    /// `null` if it is not known, as with an agent of an older release.
    #[serde(default)]
    pub workers_behind: Option<u64>,
    /// Whether the other workers keep up: together they did not take at most 1% of
    /// their requests. Then more CPUs do not help. False if no worker is behind.
    #[serde(default)]
    pub only_some_workers_behind: bool,
    /// Up to three of them, starting with the one that dropped the most.
    #[serde(default)]
    pub worst_workers: Vec<WorkerDrops>,
    /// Mean time in nanoseconds that requests were handed to the worker after they
    /// were due. Normally 0, because the timer thread hands them out before. If
    /// not, it does not get its CPU, or has more to do than it can.
    ///
    /// This, `worker_delay` and `task_delay` add up to `scheduling_delay` for each
    /// request, and therefore also their means, but not the maxima.
    pub timer_delay_mean_ns: u64,
    /// Max timer delay in nanoseconds.
    pub timer_delay_max_ns: u64,
    /// Mean time in nanoseconds from when a request was due and handed out until
    /// the worker started on it: the worker was asleep, or busy.
    pub worker_delay_mean_ns: u64,
    /// Max worker delay in nanoseconds.
    pub worker_delay_max_ns: u64,
    /// Mean time in nanoseconds from then until the request task first ran:
    /// request generation, and the wait for other tasks of the worker.
    pub task_delay_mean_ns: u64,
    /// Max task delay in nanoseconds.
    pub task_delay_max_ns: u64,
    /// Mean total scheduling delay in nanoseconds, from the due time to the start.
    pub scheduling_delay_mean_ns: u64,
    /// Max total scheduling delay in nanoseconds.
    pub scheduling_delay_max_ns: u64,
    /// Fraction of requests with total scheduling delay > 1ms.
    pub delayed_request_ratio: f64,
    /// Mean time in nanoseconds that requests waited because all connections or
    /// sockets were in use. Part of the latency, but not of the service time.
    /// Includes requests that were given up while they waited.
    #[serde(default)]
    pub connection_wait_mean_ns: u64,
    /// Longest wait for a connection in nanoseconds.
    #[serde(default)]
    pub connection_wait_max_ns: u64,
    /// Fraction of requests (0.0-1.0) that waited for a connection for longer
    /// than the server then took.
    #[serde(default)]
    pub connection_wait_ratio: f64,
    /// How long the server usually takes for a successful request, in nanoseconds:
    /// the lowest median service time of any 100 successive ones. If the mean is much
    /// higher, it was slower at times, or takes very long for some requests.
    #[serde(default)]
    pub service_time_usual_ns: Option<u64>,
    /// Mean service time in nanoseconds of the successful requests.
    #[serde(default)]
    pub service_time_mean_ns: Option<u64>,
    /// Mean time in nanoseconds that requests were handed to the worker before they
    /// were due. That is not a delay but the reserve of the timer thread. Normally
    /// close to a millisecond. `None` without requests.
    #[serde(default)]
    pub handout_lead_mean_ns: Option<u64>,
    /// Part of the time (0.0-1.0) in which workers polled while they waited for a
    /// due time, so that they start on time. They had nothing else to do then: it
    /// does not mean that they are busy. 0 if they do not do this.
    #[serde(default)]
    pub spin_ratio: f64,
    /// Completed requests relative to those that were due (1.0 = all of them).
    /// Requests that were sent late count as well. If many were, the test took
    /// longer than planned, and the request rate is below the target although
    /// this is 1.0.
    pub rate_achievement: f64,
    /// Fraction of sampled reads where RX CPU matches worker CPU. This and the
    /// next three are `None` if nothing was sampled (`--health-sample-rate`).
    pub cpu_affinity_ratio: Option<f64>,
    /// Mean TCP RTT in milliseconds from sampled TCP_INFO.
    pub tcp_rtt_mean_ms: Option<f64>,
    /// Max TCP RTT in milliseconds from sampled TCP_INFO.
    pub tcp_rtt_max_ms: Option<f64>,
    /// Fraction of the segments sent on the observed connections that were
    /// retransmissions.
    pub tcp_retransmit_ratio: Option<f64>,
    /// Overall assessment.
    pub assessment: SaturationAssessment,
    /// Requests declined by the per-core in-flight limit this window.
    /// Semantically distinct from `backpressure_drops`: in-flight drops mean
    /// "target is too slow" (saturation signal), while backpressure drops mean
    /// "worker CPU-bound" (different failure mode).
    #[serde(default)]
    pub in_flight_drops: u64,
    /// Current number of in-flight requests across all cores.
    #[serde(default)]
    pub in_flight_count: u64,
    /// How the connections of all cores were used at the same time. Absent if
    /// that is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<ConnectionUse>,
    /// In-flight capacity summed across all cores (0 = unlimited).
    #[serde(default)]
    pub in_flight_capacity: u64,
    /// Why the server counts as saturated. Empty if it does not.
    #[serde(default)]
    pub server_signals: Vec<ServerSignal>,
    /// What was noticed about the client. It counts as saturated if there is more than
    /// [`ClientSignal::TooFewConnections`].
    #[serde(default)]
    pub client_signals: Vec<ClientSignal>,
}

/// How many [`worst_workers`](SaturationInfo::worst_workers) there are at most.
pub const MAX_WORST_WORKERS: usize = 3;

/// Requests that a worker did not take in time. Counted by the timer thread, so
/// also while the worker is stuck.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WorkerDrops {
    /// Number of the worker, from 0. Its thread is called `netanvil-io-<worker>`.
    pub worker: usize,
    /// The CPU that it is pinned to, `null` if it is not.
    pub cpu: Option<usize>,
    /// Requests that were due for it, including those that it did not take.
    pub requests_due: u64,
    pub backpressure_drops: u64,
}

impl WorkerDrops {
    /// The `worst` of so many workers in one line, `None` if there are none.
    pub fn describe_worst(worst: &[Self], count: u64) -> Option<String> {
        let more = count.saturating_sub(worst.len() as u64);
        let worst: Vec<_> = worst.iter().map(|w| w.to_string()).collect();
        (!worst.is_empty()).then(|| match more {
            0 => worst.join(", "),
            _ => format!("{}, and {more} more", worst.join(", ")),
        })
    }
}

impl std::fmt::Display for WorkerDrops {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "worker {}", self.worker)?;
        if let Some(cpu) = self.cpu {
            write!(f, " (CPU {cpu})")?;
        }
        let (dropped, due) = (self.backpressure_drops, self.requests_due);
        let percent = dropped as f64 / due.max(1) as f64 * 100.0;
        write!(
            f,
            " dropped {dropped} of its {due} requests ({percent:.1}%)"
        )
    }
}

impl SaturationInfo {
    /// The workers that are behind in one line, `None` if there are none.
    pub fn describe_workers_behind(&self) -> Option<String> {
        WorkerDrops::describe_worst(&self.worst_workers, self.workers_behind.unwrap_or(0))
    }

    /// Whether requests waited for connections, or gave up, and mattered. This is no
    /// reason to call the client saturated, but may come along with others.
    pub fn has_too_few_connections(&self) -> bool {
        self.client_signals
            .contains(&ClientSignal::TooFewConnections)
    }

    /// Whether the in-flight limit is all that speaks against the server. It may
    /// then just be slow, and the limit too low for the rate.
    pub fn only_in_flight_limit(&self) -> bool {
        self.server_signals == [ServerSignal::InFlightLimit]
    }
}

/// An observation that the client does not keep up, or has too few connections.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ClientSignal {
    /// Fewer than 90% of the requests that were due were dispatched.
    TooFewRequests,
    /// More than 1% of the requests were dropped, because a worker was behind,
    /// or more than 5% were still waiting for it at the end.
    Backpressure,
    /// Requests started late: by more than 5 ms on average, or more than 10% of
    /// them by more than 1 ms.
    LateStarts,
    /// More than 5% of the requests failed inside the client, without involving
    /// the target.
    Errors,
    /// More than 5% of the requests got no connection or socket, or lost it to
    /// another request, because too many others were waiting for an answer. Or
    /// at least 10% waited for one for longer than the server then took, and so
    /// did all requests together, by more than a millisecond on average.
    ///
    /// This does not say whose fault it was. More connections would have ended the
    /// waits, but so would a faster server.
    TooFewConnections,
    /// A worker did not report for a while. Most likely a plugin call did not
    /// return.
    UnresponsiveWorker,
}

impl ClientSignal {
    /// Whether more CPUs or nodes can help.
    pub fn is_lack_of_capacity(self) -> bool {
        !matches!(
            self,
            Self::Errors | Self::TooFewConnections | Self::UnresponsiveWorker
        )
    }

    /// Whether this blames nobody.
    fn is_wait(self) -> bool {
        self == Self::TooFewConnections
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::TooFewRequests => "too few requests were dispatched",
            Self::Backpressure => "workers were too busy to take all requests",
            Self::LateStarts => "requests started late",
            Self::Errors => "requests failed inside the client",
            Self::TooFewConnections => {
                "there were too few connections for so many unanswered requests. This does not \
                 tell whether the server is at fault: more connections (--max-connections, for \
                 UDP --udp-max-sockets) or a faster server would have ended the waits. If the \
                 mean service time is much higher than the usual one, look for pauses and slow \
                 requests of the server first, as more connections only hide them"
            }
            Self::UnresponsiveWorker => {
                "a worker did not respond for a while, probably because a plugin call took too long"
            }
        }
    }

    /// Say why the client is saturated, and what helps if that is known. More CPUs
    /// do not help [if only some workers are
    /// behind](SaturationInfo::only_some_workers_behind).
    ///
    /// Too few connections are not among the reasons, as they do not saturate the
    /// client. Tell them apart from these, with [`describe`](Self::describe).
    pub fn describe_all(signals: &[Self], only_some_workers: bool) -> String {
        // Lateness and drops follow from the other reasons.
        let other: Vec<_> = signals
            .iter()
            .filter(|signal| !signal.is_lack_of_capacity() && !signal.is_wait())
            .map(|signal| signal.describe())
            .collect();
        match other.is_empty() {
            true if only_some_workers && signals.contains(&Self::Backpressure) => {
                "only some workers were behind: check what else runs on their CPUs".into()
            }
            true => "add more cores or nodes".into(),
            false => other.join(", "),
        }
    }
}

/// An observation that the server does not keep up.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ServerSignal {
    /// More than 5% of the requests failed, leaving out those that failed inside the
    /// client.
    Errors,
    /// The p99 service time exceeds 5 seconds.
    SlowResponses,
    /// The in-flight limit was reached: requests were not sent, because too many
    /// others were unanswered.
    InFlightLimit,
    /// Nothing was answered for much longer than answers took before, while
    /// more and more requests were waiting.
    NoResponses,
    /// More than 5% of the requests were unfinished at the end of the test.
    /// Also happens if the drain timeout is short compared to the latency.
    Unfinished,
}

/// Classification of where the bottleneck is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum SaturationAssessment {
    /// All signals healthy — generating at target rate, no backpressure.
    #[default]
    Healthy,
    /// Client can't generate fast enough, see [`ClientSignal`].
    ClientSaturated,
    /// Server can't handle the load — latency/errors rising. If requests also waited
    /// for connections, the client signals say so.
    ServerSaturated,
    /// Both client and server are struggling.
    BothSaturated,
    /// Requests waited for connections, and that is all that was noticed. It can be
    /// the fault of either side, see [`ClientSignal::TooFewConnections`].
    WaitedForConnections,
}

impl SaturationAssessment {
    /// The assessment if these are at fault, and if requests had to wait for
    /// connections. The waits only count if nobody is, as they blame nobody.
    fn of(client: bool, server: bool, waits: bool) -> Self {
        match (client, server) {
            (true, true) => Self::BothSaturated,
            (true, false) => Self::ClientSaturated,
            (false, true) => Self::ServerSaturated,
            (false, false) if waits => Self::WaitedForConnections,
            (false, false) => Self::Healthy,
        }
    }

    /// The conclusion from what was noticed.
    pub fn from_signals(client: &[ClientSignal], server: &[ServerSignal]) -> Self {
        Self::of(
            !client.iter().all(|signal| signal.is_wait()),
            !server.is_empty(),
            client.iter().any(|signal| signal.is_wait()),
        )
    }

    /// Whether the client is at fault, alone or not.
    pub fn is_client_saturated(self) -> bool {
        matches!(self, Self::ClientSaturated | Self::BothSaturated)
    }

    /// Whether the server is at fault, alone or not.
    pub fn is_server_saturated(self) -> bool {
        matches!(self, Self::ServerSaturated | Self::BothSaturated)
    }

    /// The assessment of two nodes together.
    pub fn combined_with(self, other: Self) -> Self {
        Self::of(
            self.is_client_saturated() || other.is_client_saturated(),
            self.is_server_saturated() || other.is_server_saturated(),
            [self, other].contains(&Self::WaitedForConnections),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn more_connections_help_if_any_request_could_have_one() {
        let of = |waiting, at_file_limit| ConnectionUse {
            open: 10,
            waiting,
            at_file_limit,
            has_streams: false,
        };
        let sum = |all: [ConnectionUse; 3]| all.into_iter().sum::<ConnectionUse>();
        let whole = sum([of(3, true), of(0, false), of(4, true)]);
        assert_eq!(
            whole,
            ConnectionUse {
                open: 30,
                ..of(7, true)
            }
        );
        assert!(!sum([of(3, true), of(1, false), of(4, true)]).at_file_limit);
        assert!(!sum([of(1, false), of(3, true), of(0, false)]).at_file_limit);
        assert!(!sum([of(0, false); 3]).at_file_limit);
    }

    #[test]
    fn waits_for_connections_blame_nobody() {
        use ClientSignal::{LateStarts, TooFewConnections};
        use SaturationAssessment::*;
        let of = SaturationAssessment::from_signals;
        let server = [ServerSignal::Errors];
        assert_eq!(of(&[], &[]), Healthy);
        assert_eq!(of(&[TooFewConnections], &[]), WaitedForConnections);
        assert_eq!(of(&[TooFewConnections], &server), ServerSaturated);
        assert_eq!(of(&[TooFewConnections, LateStarts], &[]), ClientSaturated);
        assert_eq!(of(&[LateStarts], &server), BothSaturated);
    }

    /// Otherwise, "saturated" would come with a text that says that this is not known,
    /// and without what helps.
    #[test]
    fn waits_for_connections_are_no_reason_of_a_saturated_client() {
        use ClientSignal::*;
        let describe = |signals: &[ClientSignal]| ClientSignal::describe_all(signals, false);
        let more_cores = "add more cores or nodes";
        assert_eq!(describe(&[LateStarts]), more_cores);
        assert_eq!(describe(&[LateStarts, TooFewConnections]), more_cores);
        let errors = "requests failed inside the client";
        assert_eq!(describe(&[LateStarts, Errors, TooFewConnections]), errors);
        let some = ClientSignal::describe_all(&[Backpressure, TooFewConnections], true);
        assert!(some.starts_with("only some workers"), "{some}");
    }

    #[test]
    fn nodes_together_have_the_faults_of_all() {
        use SaturationAssessment::*;
        for (a, b, both) in [
            (Healthy, Healthy, Healthy),
            (Healthy, WaitedForConnections, WaitedForConnections),
            (Healthy, ClientSaturated, ClientSaturated),
            (Healthy, BothSaturated, BothSaturated),
            (WaitedForConnections, ClientSaturated, ClientSaturated),
            (WaitedForConnections, ServerSaturated, ServerSaturated),
            (ServerSaturated, ClientSaturated, BothSaturated),
        ] {
            assert_eq!(a.combined_with(b), both, "{a:?} {b:?}");
            assert_eq!(b.combined_with(a), both, "{b:?} {a:?}");
        }
    }

    #[test]
    fn packet_loss_is_a_range_if_requests_were_given_up() {
        let packets = |received, lost, given_up| PacketCounterDeltas {
            sent: 100,
            received,
            lost,
            given_up,
            surplus: 0,
        };
        let text = |p: PacketCounterDeltas| p.describe_loss();
        assert_eq!(text(packets(0, 0, 0)), None);
        assert_eq!(
            text(packets(90, 10, 0)).unwrap(),
            "10.00% (10 of 100 datagrams got no reply)"
        );
        assert_eq!(
            text(packets(90, 2, 8)).unwrap(),
            "2.00% to 10.00% (2 of 100 datagrams got no reply; gave up early on 8)"
        );
        // Datagrams that are still on their way say nothing about loss.
        assert_eq!(
            packets(8, 1, 1).loss(),
            Some(LossRange { min: 0.1, max: 0.2 })
        );

        // At most as many losses are hidden as there are replies too many.
        let surplus = |received, surplus| PacketCounterDeltas {
            surplus,
            ..packets(received, 10, 0)
        };
        assert_eq!(
            text(surplus(90, 5)).unwrap(),
            "10.00% to 15.00% (10 of 100 datagrams got no reply; 5 surplus replies may hide more)"
        );
        assert_eq!(surplus(90, 500).loss().unwrap().max, 1.0);
    }
}
