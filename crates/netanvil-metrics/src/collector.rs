use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use base64::prelude::{Engine, BASE64_STANDARD as BASE64};
use hdrhistogram::Histogram;
use netanvil_types::config::ResponseSignalConfig;
use netanvil_types::text::printable;
use netanvil_types::{
    header_value_bytes, ConnectionWaits, Counts, ExecutionResult, FailureKind, FirstErrors,
    GenerateError, HeaderCounts, MetricsCollector, MetricsSnapshot, NoopPacketSource, Outcome,
    PacketCounterSource, SignalValues, TimingBreakdown, MAX_HEADER_VALUE_BYTES, MAX_SIGNAL_VALUE,
};

use crate::histogram::{new_latency_histogram, new_size_histogram, MAX_LATENCY_NS};

/// The histograms of one reporting window. `snapshot` hands them over by
/// swapping in a spare set, so the I/O core neither copies nor clears them.
struct WindowHistograms {
    response_time: Histogram<u64>,
    service_time: Histogram<u64>,
    size: Histogram<u64>,
}

impl WindowHistograms {
    fn new() -> Self {
        Self {
            response_time: new_latency_histogram(),
            service_time: new_latency_histogram(),
            size: new_size_histogram(),
        }
    }
}

/// Spare histogram sets to keep. More than a few are only in circulation if
/// the consumer of the snapshots has fallen behind.
const MAX_SPARES: usize = 4;

/// How many different values of a tracked response header each core counts
/// separately. A header with an ID in it has a new one in every response.
const MAX_HEADER_VALUES: usize = 100;

/// Longer header values are cut off.
const MAX_HEADER_VALUE_LEN: usize = 256;

/// HDR histogram-based metrics collector for a single core.
///
/// Uses `RefCell`/`Cell` for interior mutability — this is `!Send` by design.
/// Each core gets its own collector, shared via `Rc` with spawned tasks.
///
/// Generic over `P: PacketCounterSource` so protocol-specific executors can
/// inject packet-level counters (UDP loss bitmap, TCP_INFO, etc.) that get
/// populated inside `snapshot()`.  Defaults to [`NoopPacketSource`] (zero cost).
pub struct HdrMetricsCollector<P: PacketCounterSource = NoopPacketSource> {
    window: RefCell<WindowHistograms>,
    /// Empty histograms returned by `recycle`, ready for the next windows.
    spares: RefCell<Vec<WindowHistograms>>,
    /// Response times beyond the histogram range in this window.
    latency_overflow_count: Cell<u64>,
    counts: Cell<Counts>,
    first_errors: RefCell<FirstErrors<Instant>>,
    window_start: Cell<Instant>,
    /// What time it is for the thread of this collector.
    now: fn() -> Instant,
    /// HTTP status codes >= this threshold count as errors.
    /// 0 means only transport errors count (error field set).
    error_threshold: u16,
    // Decomposed scheduling delay tracking (per-window, reset on snapshot).
    handout_lead_sum_ns: Cell<u64>,
    timer_delay_sum_ns: Cell<u64>,
    timer_delay_max_ns: Cell<u64>,
    worker_delay_sum_ns: Cell<u64>,
    worker_delay_max_ns: Cell<u64>,
    task_delay_sum_ns: Cell<u64>,
    task_delay_max_ns: Cell<u64>,
    total_delay_sum_ns: Cell<u64>,
    total_delay_max_ns: Cell<u64>,
    total_delay_count_over_1ms: Cell<u64>,
    connection_waits: Cell<ConnectionWaits>,
    /// Response header names to track value distributions for.
    tracked_headers: Vec<String>,
    header_counts: RefCell<HeaderCounts>,
    /// The values that are counted separately, for each tracked header.
    /// They stay the same in all windows, so that a result cannot get too
    /// large either.
    known_header_values: RefCell<Vec<HashSet<String>>>,
    /// See [`MAX_HEADER_VALUE_BYTES`].
    header_value_bytes: Cell<usize>,
    /// Whether MD5 body checking is enabled.
    check_md5: bool,
    /// Response signal extraction configs.
    response_signal_configs: Vec<ResponseSignalConfig>,
    response_signals: RefCell<HashMap<String, SignalValues<Instant>>>,
    /// Shared CPU affinity counters. Written by the HTTP executor, drained
    /// by snapshot(). None when health sampling is disabled.
    affinity_counters: Option<std::rc::Rc<crate::health::CpuAffinityCounters>>,
    /// Shared TCP health counters. Written by the HTTP executor, drained
    /// by snapshot(). None when health sampling is disabled.
    tcp_health_counters: Option<std::rc::Rc<crate::health::TcpHealthCounters>>,
    /// Protocol-level packet counter source (UDP loss, TCP_INFO, etc.).
    packet_source: P,
    /// Generator failures since the start, which paces their logging.
    generator_errors_total: Cell<u64>,
}

impl HdrMetricsCollector {
    /// Create a new collector with no packet counter source.
    pub fn new(error_threshold: u16, tracked_headers: Vec<String>, check_md5: bool) -> Self {
        Self::with_signal_configs(error_threshold, tracked_headers, check_md5, vec![])
    }

    /// Create a collector with response signal extraction (no packet source).
    pub fn with_signal_configs(
        error_threshold: u16,
        tracked_headers: Vec<String>,
        check_md5: bool,
        response_signal_configs: Vec<ResponseSignalConfig>,
    ) -> Self {
        Self::with_packet_source(
            error_threshold,
            tracked_headers,
            check_md5,
            response_signal_configs,
            NoopPacketSource,
        )
    }
}

impl<P: PacketCounterSource> HdrMetricsCollector<P> {
    /// Create a collector with a protocol-specific packet counter source.
    pub fn with_packet_source(
        error_threshold: u16,
        tracked_headers: Vec<String>,
        check_md5: bool,
        response_signal_configs: Vec<ResponseSignalConfig>,
        packet_source: P,
    ) -> Self {
        Self {
            window: RefCell::new(WindowHistograms::new()),
            spares: RefCell::new(vec![WindowHistograms::new()]),
            latency_overflow_count: Cell::new(0),
            counts: Cell::default(),
            first_errors: RefCell::default(),
            window_start: Cell::new(Instant::now()),
            now: Instant::now,
            error_threshold,
            handout_lead_sum_ns: Cell::new(0),
            timer_delay_sum_ns: Cell::new(0),
            timer_delay_max_ns: Cell::new(0),
            worker_delay_sum_ns: Cell::new(0),
            worker_delay_max_ns: Cell::new(0),
            task_delay_sum_ns: Cell::new(0),
            task_delay_max_ns: Cell::new(0),
            total_delay_sum_ns: Cell::new(0),
            total_delay_max_ns: Cell::new(0),
            total_delay_count_over_1ms: Cell::new(0),
            connection_waits: Cell::default(),
            known_header_values: RefCell::new(vec![HashSet::new(); tracked_headers.len()]),
            header_value_bytes: Cell::new(0),
            tracked_headers,
            header_counts: RefCell::default(),
            check_md5,
            response_signal_configs,
            response_signals: RefCell::default(),
            affinity_counters: None,
            tcp_health_counters: None,
            packet_source,
            generator_errors_total: Cell::new(0),
        }
    }
}

impl<P: PacketCounterSource> HdrMetricsCollector<P> {
    /// Take the time of the windows from this clock instead of that of the
    /// system, beginning with a new window. The requests of a worker have a
    /// clock that a test can simulate; this crate does not know it.
    pub fn set_clock(&mut self, now: fn() -> Instant) {
        self.now = now;
        self.window_start.set(now());
    }

    /// Set the shared CPU affinity counters (written by the HTTP executor,
    /// drained by snapshot()). Call once during per-core setup.
    pub fn set_affinity_counters(
        &mut self,
        counters: std::rc::Rc<crate::health::CpuAffinityCounters>,
    ) {
        self.affinity_counters = Some(counters);
    }

    /// Set the shared TCP health counters.
    pub fn set_tcp_health_counters(
        &mut self,
        counters: std::rc::Rc<crate::health::TcpHealthCounters>,
    ) {
        self.tcp_health_counters = Some(counters);
    }
}

impl<P: PacketCounterSource> HdrMetricsCollector<P> {
    /// Track the decomposed scheduling delay for saturation detection. It says
    /// something about the client, so it counts whatever the outcome was.
    /// Returns the total delay from intended time to start of execution.
    fn record_scheduling_delay(&self, result: &ExecutionResult) -> u64 {
        let delays = result.delays();
        let timer_delay_ns = delays.timer.as_nanos() as u64;
        let worker_delay_ns = delays.worker.as_nanos() as u64;
        let task_delay_ns = delays.task.as_nanos() as u64;
        self.handout_lead_sum_ns
            .set(self.handout_lead_sum_ns.get() + result.handout_lead().as_nanos() as u64);
        let total_delay_ns = result
            .dispatch_time
            .saturating_duration_since(result.intended_time)
            .as_nanos() as u64;

        self.timer_delay_sum_ns
            .set(self.timer_delay_sum_ns.get() + timer_delay_ns);
        if timer_delay_ns > self.timer_delay_max_ns.get() {
            self.timer_delay_max_ns.set(timer_delay_ns);
        }
        self.worker_delay_sum_ns
            .set(self.worker_delay_sum_ns.get() + worker_delay_ns);
        if worker_delay_ns > self.worker_delay_max_ns.get() {
            self.worker_delay_max_ns.set(worker_delay_ns);
        }
        self.task_delay_sum_ns
            .set(self.task_delay_sum_ns.get() + task_delay_ns);
        if task_delay_ns > self.task_delay_max_ns.get() {
            self.task_delay_max_ns.set(task_delay_ns);
        }
        self.total_delay_sum_ns
            .set(self.total_delay_sum_ns.get() + total_delay_ns);
        if total_delay_ns > self.total_delay_max_ns.get() {
            self.total_delay_max_ns.set(total_delay_ns);
        }
        if total_delay_ns > 1_000_000 {
            // > 1ms
            self.total_delay_count_over_1ms
                .set(self.total_delay_count_over_1ms.get() + 1);
        }
        total_delay_ns
    }
}

impl<P: PacketCounterSource> HdrMetricsCollector<P> {
    fn update_counts(&self, f: impl FnOnce(&mut Counts)) {
        let mut counts = self.counts.get();
        f(&mut counts);
        self.counts.set(counts);
    }

    /// Returns the wait in nanoseconds.
    fn record_connection_wait(&self, timing: &TimingBreakdown) -> u64 {
        let wait_ns = saturating_ns(timing.connection_wait);
        let mut waits = self.connection_waits.get();
        waits.add(wait_ns, saturating_ns(timing.service_time()));
        self.connection_waits.set(waits);
        wait_ns
    }

    /// One sample in each histogram. The response time starts at the intended
    /// send time, so a request that had to wait in the client counts with that
    /// wait, exactly once. The service time contains none of its waits.
    fn record_latency(&self, result: &ExecutionResult, total_delay_ns: u64) {
        let service_ns = saturating_ns(result.timing.service_time());
        let response_ns = total_delay_ns.saturating_add(saturating_ns(result.timing.total));
        if response_ns > MAX_LATENCY_NS {
            self.latency_overflow_count
                .set(self.latency_overflow_count.get() + 1);
        }
        let mut window = self.window.borrow_mut();
        window.response_time.saturating_record(response_ns.max(1));
        window.service_time.saturating_record(service_ns.max(1));
    }

    /// Keep the message if it is the first of its kind in this window.
    fn note_error(&self, kind: FailureKind, result: &ExecutionResult) {
        let mut first = self.first_errors.borrow_mut();
        if !first.lacks(kind) {
            return;
        }
        let message = match (&result.error, result.status) {
            (Some(error), _) => error.to_string(),
            (None, Some(status)) => format!("answered with status {status}"),
            // Neither: it would have been a success.
            (None, None) => return,
        };
        first.add(kind, result.dispatch_time + result.timing.total, &message);
    }

    fn count_header_values(&self, headers: &[(String, String)]) {
        let mut counts = self.header_counts.borrow_mut();
        let mut known = self.known_header_values.borrow_mut();
        for (tracked, known) in self.tracked_headers.iter().zip(known.iter_mut()) {
            for (name, value) in headers {
                if !name.eq_ignore_ascii_case(tracked) {
                    continue;
                }
                let value = truncate(value, MAX_HEADER_VALUE_LEN);
                if !counts.contains_key(tracked) {
                    counts.insert(tracked.clone(), Default::default());
                }
                let seen = counts.get_mut(tracked).expect("just inserted");
                if let Some(count) = seen.values.get_mut(value) {
                    *count += 1;
                } else if known.contains(value) {
                    seen.values.insert(value.to_string(), 1);
                } else if known.len() < MAX_HEADER_VALUES && self.has_room_for(value) {
                    known.insert(value.to_string());
                    seen.values.insert(value.to_string(), 1);
                } else {
                    seen.other += 1;
                }
            }
        }
    }

    /// Whether another value of a header can be known. If so, that counts.
    fn has_room_for(&self, value: &str) -> bool {
        let bytes = self.header_value_bytes.get() + header_value_bytes(value);
        let has_room = bytes <= MAX_HEADER_VALUE_BYTES;
        if has_room {
            self.header_value_bytes.set(bytes);
        }
        has_room
    }

    fn extract_signals(&self, headers: &[(String, String)], received: Instant) {
        let mut signals = self.response_signals.borrow_mut();
        for config in &self.response_signal_configs {
            for (name, value) in headers {
                if !name.eq_ignore_ascii_case(&config.header) {
                    continue;
                }
                // "NaN" and "inf" are numbers to the parser.
                let is_usable = |value: &f64| value.abs() <= MAX_SIGNAL_VALUE;
                let Some(value) = value.parse::<f64>().ok().filter(is_usable) else {
                    continue;
                };
                let new = SignalValues::new(value, received);
                match signals.get_mut(config.signal_name()) {
                    Some(values) => values.merge(&new),
                    None => {
                        signals.insert(config.signal_name().to_string(), new);
                    }
                }
            }
        }
    }
}

fn saturating_ns(time: Duration) -> u64 {
    time.as_nanos().try_into().unwrap_or(u64::MAX)
}

fn truncate(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let end = (0..=max).rev().find(|&i| value.is_char_boundary(i));
    &value[..end.unwrap_or(0)]
}

/// Whether the body has the MD5 that the headers claim. True if they do not
/// claim any.
fn md5_matches(headers: &[(String, String)], body: &[u8]) -> bool {
    let claimed = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-md5"));
    let Some((_, claimed)) = claimed else {
        return true;
    };
    let digest = md5::compute(body);
    // Base64 by the standard, but some servers send hex.
    BASE64.encode(*digest) == *claimed || format!("{digest:x}").eq_ignore_ascii_case(claimed)
}

impl<P: PacketCounterSource> MetricsCollector for HdrMetricsCollector<P> {
    fn record(&self, result: &ExecutionResult) {
        let total_delay_ns = self.record_scheduling_delay(result);
        let connection_wait_ns = self.record_connection_wait(&result.timing);
        let outcome = result.outcome(self.error_threshold);
        self.update_counts(|counts| {
            counts.add_outcome(outcome);
            counts.connection_wait_ns += connection_wait_ns;
            // Traffic counts whatever came of the request, e.g. the part of a
            // response that arrived before a timeout.
            counts.bytes_sent += result.bytes_sent;
            counts.bytes_received += result.bytes_received;
            if let Some(outcome) = result.timing.fast_open {
                counts.fast_open.add(outcome);
            }
        });

        if let Some(kind) = FailureKind::of(outcome) {
            self.note_error(kind, result);
        }

        // How long a failure takes says nothing about how fast the target
        // answers. A refused connection takes microseconds, a timeout as long
        // as the client is willing to wait.
        if outcome == Outcome::Success {
            self.record_latency(result, total_delay_ns);
        }

        let answered = matches!(outcome, Outcome::Success | Outcome::Rejected);
        if answered && result.response_size > 0 {
            let mut window = self.window.borrow_mut();
            window.size.saturating_record(result.response_size);
        }
        let Some(headers) = &result.response_headers else {
            return;
        };
        self.count_header_values(headers);
        self.extract_signals(headers, result.dispatch_time + result.timing.total);
        if self.check_md5 && answered {
            if let Some(body) = &result.response_body {
                if !md5_matches(headers, body) {
                    self.update_counts(|counts| counts.md5_mismatches += 1);
                }
            }
        }
    }

    fn record_generator_error(&self, error: &GenerateError) {
        self.update_counts(|counts| counts.generator_errors += 1);
        let mut first = self.first_errors.borrow_mut();
        if first.lacks(FailureKind::GeneratorError) {
            first.add(FailureKind::GeneratorError, Instant::now(), &error.0);
        }
        let total = self.generator_errors_total.get() + 1;
        self.generator_errors_total.set(total);
        // A broken generator tends to fail on every request, so log at
        // exponentially growing intervals.
        if total.is_power_of_two() {
            let error = printable(&error.0);
            tracing::error!(%error, total, "generate() failed; no request was sent");
        }
    }

    fn flush_outstanding(&self) {
        self.packet_source.flush_outstanding();
    }

    fn forget_outstanding(&self) {
        self.packet_source.forget_outstanding();
    }

    fn counts(&self) -> Counts {
        self.counts.get()
    }

    fn snapshot(&self) -> MetricsSnapshot {
        let now = (self.now)();
        let pkt_deltas = self.packet_source.take_packet_deltas();

        let spare = self.spares.borrow_mut().pop();
        let window = self
            .window
            .replace(spare.unwrap_or_else(WindowHistograms::new));

        // Drain shared CPU affinity counters (atomically read and reset).
        let (aff_hits, aff_misses, aff_unknown) = self
            .affinity_counters
            .as_ref()
            .map(|c| c.drain())
            .unwrap_or((0, 0, 0));

        // Drain shared TCP health counters.
        let tcp_snap = self
            .tcp_health_counters
            .as_ref()
            .map(|c| c.drain())
            .unwrap_or_default();

        let snapshot = MetricsSnapshot {
            latency_histogram: window.response_time,
            service_time_histogram: window.service_time,
            latency_overflow_count: self.latency_overflow_count.take(),
            counts: self.counts.take(),
            first_errors: self.first_errors.take(),
            window_start: self.window_start.get(),
            window_end: now,
            handout_lead_sum_ns: self.handout_lead_sum_ns.get(),
            // Only the worker knows these two.
            spin_ns: 0,
            worker_ns: 0,
            timer_delay_sum_ns: self.timer_delay_sum_ns.get(),
            timer_delay_max_ns: self.timer_delay_max_ns.get(),
            worker_delay_sum_ns: self.worker_delay_sum_ns.get(),
            worker_delay_max_ns: self.worker_delay_max_ns.get(),
            task_delay_sum_ns: self.task_delay_sum_ns.get(),
            task_delay_max_ns: self.task_delay_max_ns.get(),
            total_delay_sum_ns: self.total_delay_sum_ns.get(),
            total_delay_max_ns: self.total_delay_max_ns.get(),
            total_delay_count_over_1ms: self.total_delay_count_over_1ms.get(),
            connection_waits: self.connection_waits.take(),
            last_start: None,
            header_counts: self.header_counts.take(),
            response_size_histogram: window.size,
            response_signals: self.response_signals.take(),
            cpu_affinity_hits: aff_hits,
            cpu_affinity_misses: aff_misses,
            cpu_affinity_unknown: aff_unknown,
            tcp_rtt_sum_us: tcp_snap.rtt_sum_us,
            tcp_rtt_count: tcp_snap.rtt_count,
            tcp_rtt_max_us: tcp_snap.rtt_max_us,
            tcp_segments_sent: tcp_snap.segments_sent,
            tcp_retransmits: tcp_snap.retransmits,
            packets_sent: pkt_deltas.sent,
            packets_received: pkt_deltas.received,
            packets_lost: pkt_deltas.lost,
            packets_given_up: pkt_deltas.given_up,
            packets_surplus: pkt_deltas.surplus,
            // Stamped by the I/O worker before sending, like `last_start` and
            // some of the counts.
            in_flight_count: 0,
            connections: None,
            in_flight_capacity: 0,
            abandoned_requests: 0,
            warmup: false,
        };

        // Reset for next window
        self.window_start.set(now);
        self.handout_lead_sum_ns.set(0);
        self.timer_delay_sum_ns.set(0);
        self.timer_delay_max_ns.set(0);
        self.worker_delay_sum_ns.set(0);
        self.worker_delay_max_ns.set(0);
        self.task_delay_sum_ns.set(0);
        self.task_delay_max_ns.set(0);
        self.total_delay_sum_ns.set(0);
        self.total_delay_max_ns.set(0);
        self.total_delay_count_over_1ms.set(0);

        snapshot
    }

    fn recycle(&self, spent: MetricsSnapshot) {
        let histograms = WindowHistograms {
            response_time: spent.latency_histogram,
            service_time: spent.service_time_histogram,
            size: spent.response_size_histogram,
        };
        debug_assert!(
            histograms.response_time.is_empty()
                && histograms.service_time.is_empty()
                && histograms.size.is_empty(),
            "recycled snapshots must be cleared first"
        );
        let mut spares = self.spares.borrow_mut();
        if spares.len() < MAX_SPARES {
            spares.push(histograms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::{ClientError, ExecutionError, TimingBreakdown};
    use std::time::Duration;

    fn make_result(latency: Duration, error: Option<ExecutionError>) -> ExecutionResult {
        let now = Instant::now();
        ExecutionResult {
            request_id: 0,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            timing: TimingBreakdown {
                total: latency,
                ..Default::default()
            },
            status: if error.is_none() {
                Some(200)
            } else {
                Some(500)
            },
            bytes_sent: 0,
            bytes_received: 1500,
            response_size: 1024,
            error,
            response_headers: None,
            response_body: None,
        }
    }

    #[test]
    fn record_and_snapshot() {
        let collector = HdrMetricsCollector::new(0, vec![], false);

        // Record 100 requests with 10ms latency
        for _ in 0..100 {
            collector.record(&make_result(Duration::from_millis(10), None));
        }

        let snapshot = collector.snapshot();
        assert_eq!(snapshot.counts.requests, 100);
        assert_eq!(snapshot.counts.errors, 0);
        assert_eq!(snapshot.counts.bytes_received, 100 * 1500);

        // After snapshot, counters are reset
        let snapshot2 = collector.snapshot();
        assert_eq!(snapshot2.counts.requests, 0);
    }

    #[test]
    fn requests_that_were_not_sent_are_errors_without_a_latency() {
        use netanvil_types::ClientError;
        let collector = HdrMetricsCollector::new(0, vec![], false);
        let exhausted = ClientError::PoolExhausted { limit: 1 };
        for error in [
            ExecutionError::Connect("refused".into()),
            ExecutionError::Tls("bad certificate".into()),
            exhausted.into(),
            ExecutionError::Timeout,
        ] {
            collector.record(&make_result(Duration::from_micros(10), Some(error)));
        }
        let snapshot = collector.snapshot();
        assert_eq!((snapshot.counts.requests, snapshot.counts.errors), (4, 4));
        assert_eq!(snapshot.counts.timeouts, 1);
        assert!(snapshot.latency_histogram.is_empty());
        assert!(snapshot.service_time_histogram.is_empty());
        // Bytes that did arrive are traffic all the same.
        assert_eq!(snapshot.counts.bytes_received, 4 * 1500);

        // Nor does it have one if it was sent, but the response was broken.
        let broken = ExecutionError::Protocol("not a response".into());
        collector.record(&make_result(Duration::from_millis(10), Some(broken)));
        assert!(collector.snapshot().latency_histogram.is_empty());
    }

    #[test]
    fn the_first_message_of_each_kind_of_error_is_kept() {
        let collector = HdrMetricsCollector::new(400, vec![], false);
        let refused = |n| Some(ExecutionError::Connect(format!("refused {n}")));
        for error in [None, refused(1), refused(2)] {
            collector.record(&make_result(Duration::from_millis(1), error));
        }
        let rejected = ExecutionResult {
            status: Some(503),
            ..make_result(Duration::from_millis(1), None)
        };
        collector.record(&rejected);
        collector.record_generator_error(&GenerateError("no data".into()));
        let shown = |snapshot: &MetricsSnapshot| -> Vec<_> {
            let all = snapshot.first_errors.list().into_iter();
            all.map(|e| (e.outcome, e.message)).collect()
        };
        let first = collector.snapshot();
        let connect = ExecutionError::Connect("refused 1".into()).to_string();
        let expected = [
            (FailureKind::Rejected, "answered with status 503".into()),
            (FailureKind::NotConnected, connect),
            (FailureKind::GeneratorError, "no data".into()),
        ];
        assert_eq!(shown(&first), expected);
        // Of the whole test, only the first window counts.
        collector.record(&make_result(Duration::from_millis(1), refused(3)));
        let second = collector.snapshot();
        assert_eq!(second.first_errors.list().len(), 1);
        for order in [[&first, &second], [&second, &first]] {
            let mut all = crate::AggregateMetrics::new();
            order.into_iter().for_each(|snapshot| all.merge(snapshot));
            assert_eq!(all.first_errors().list(), first.first_errors.list());
        }
    }

    #[test]
    fn error_counting() {
        let collector = HdrMetricsCollector::new(0, vec![], false);

        collector.record(&make_result(Duration::from_millis(10), None));
        collector.record(&make_result(
            Duration::from_millis(10),
            Some(ExecutionError::Timeout),
        ));
        collector.record(&make_result(Duration::from_millis(10), None));

        let snapshot = collector.snapshot();
        assert_eq!(snapshot.counts.requests, 3);
        assert_eq!(snapshot.counts.errors, 1);
    }

    /// A result that started `delay` after its intended time.
    fn delayed(delay: Duration, service: Duration) -> ExecutionResult {
        let mut result = make_result(service, None);
        result.dispatch_time = result.intended_time + delay;
        result
    }

    fn assert_close(actual_ns: u64, expected: Duration) {
        let expected_ns = expected.as_nanos() as u64;
        assert!(
            actual_ns.abs_diff(expected_ns) <= expected_ns / 100,
            "expected about {expected:?}, got {actual_ns}ns"
        );
    }

    #[test]
    fn md5_check_accepts_base64_and_hex() {
        for (md5, expected) in [
            ("XUFAKrxLKna5cZ2REBfFkg==", 0),
            ("5d41402abc4b2a76b9719d911017c592", 0),
            ("5D41402ABC4B2A76B9719D911017C592", 0),
            ("1B2M2Y8AsgTpgAmY7PhCfg==", 1),
        ] {
            let collector = HdrMetricsCollector::new(0, vec![], true);
            collector.record(&ExecutionResult {
                response_headers: Some(vec![("content-md5".into(), md5.into())]),
                response_body: Some("hello".into()),
                ..make_result(Duration::from_millis(1), None)
            });
            assert_eq!(
                collector.snapshot().counts.md5_mismatches,
                expected,
                "{md5}"
            );
        }
    }

    #[test]
    fn delayed_requests_give_one_sample_measured_from_the_intended_time() {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        for _ in 0..10 {
            collector.record(&delayed(Duration::from_secs(1), Duration::from_millis(5)));
        }

        let snapshot = collector.snapshot();
        assert_eq!(snapshot.latency_histogram.len(), 10);
        assert_eq!(snapshot.service_time_histogram.len(), 10);
        // Even the fastest sample contains the delay.
        assert_close(
            snapshot.latency_histogram.min(),
            Duration::from_millis(1005),
        );
        assert_close(
            snapshot.service_time_histogram.max(),
            Duration::from_millis(5),
        );
    }

    #[test]
    fn values_beyond_the_range_saturate_and_are_counted() {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        collector.record(&make_result(Duration::from_secs(90), None));
        collector.record(&delayed(
            Duration::from_secs(2 * 3600),
            Duration::from_secs(1),
        ));

        let snapshot = collector.snapshot();
        assert_eq!(snapshot.latency_histogram.len(), 2);
        assert_close(snapshot.latency_histogram.min(), Duration::from_secs(90));
        assert_close(snapshot.latency_histogram.max(), Duration::from_secs(3600));
        assert_eq!(snapshot.latency_overflow_count, 1);
        assert_eq!(collector.snapshot().latency_overflow_count, 0);
    }

    #[test]
    fn failures_have_no_latency() {
        let collector = HdrMetricsCollector::new(400, vec![], false);
        // It takes no time to be refused.
        for error in [
            ExecutionError::Connect("refused".into()),
            ExecutionError::Protocol("connection reset".into()),
            ClientError::PoolExhausted { limit: 1 }.into(),
        ] {
            collector.record(&make_result(Duration::from_micros(10), Some(error)));
        }
        collector.record(&ExecutionResult {
            status: Some(503),
            ..make_result(Duration::from_micros(10), None)
        });
        collector.record(&make_result(Duration::from_millis(100), None));

        let snapshot = collector.snapshot();
        let counts = snapshot.counts;
        assert_eq!((counts.requests, counts.errors), (5, 4));
        assert_eq!((counts.not_connected, counts.client_errors), (1, 1));
        assert_eq!((counts.rejected, counts.broken()), (1, 1));
        assert_eq!(snapshot.latency_histogram.len(), 1);
        assert_eq!(snapshot.service_time_histogram.len(), 1);
        assert_close(snapshot.latency_histogram.min(), Duration::from_millis(100));
        // What arrived is traffic all the same.
        assert_eq!(counts.bytes_received, 5 * 1500);
    }

    #[test]
    fn signals_can_be_negative_and_must_be_finite() {
        let signal = ResponseSignalConfig {
            header: "x-load".into(),
            signal_name: None,
            aggregation: Default::default(),
        };
        let collector = HdrMetricsCollector::with_signal_configs(0, vec![], false, vec![signal]);
        for load in ["-3", "NaN", "inf", "1e300", "-1e300", "-5"] {
            collector.record(&ExecutionResult {
                response_headers: Some(vec![("X-Load".into(), load.into())]),
                ..make_result(Duration::from_millis(1), None)
            });
        }
        let signals = collector.snapshot().response_signals;
        let load = signals["x-load"];
        assert_eq!((load.sum, load.count), (-8.0, 2));
        assert_eq!((load.max, load.last), (-3.0, -5.0));
    }

    /// With the hundred of each header, a target could fill many megabytes.
    #[test]
    fn the_values_of_all_headers_have_a_limited_size() {
        let names: Vec<_> = (0..20).map(|i| format!("x-{i}")).collect();
        let nodes = [0, 1].map(|node| {
            let collector = HdrMetricsCollector::new(0, names.clone(), false);
            for i in 0..MAX_HEADER_VALUES {
                let value = format!("{node}-{i}-{}", "x".repeat(MAX_HEADER_VALUE_LEN));
                let headers = names.iter().map(|name| (name.clone(), value.clone()));
                collector.record(&ExecutionResult {
                    response_headers: Some(headers.collect()),
                    ..make_result(Duration::from_millis(1), None)
                });
            }
            collector.snapshot().header_counts
        });
        let size = |counts: &HeaderCounts| {
            let values = counts.values().flat_map(|header| header.values.keys());
            values.map(String::len).sum::<usize>()
        };
        let mut sum = nodes[0].clone();
        netanvil_types::merge_header_counts(&mut sum, &nodes[1]);
        for counts in [&nodes[0], &sum] {
            let size = size(counts);
            assert!((200_000..=256 * 1024).contains(&size), "{size}");
        }
        // The others are not lost.
        let responses = |header: &netanvil_types::HeaderValues| {
            header.values.values().sum::<u64>() + header.other
        };
        for header in sum.values() {
            assert_eq!(responses(header), 2 * MAX_HEADER_VALUES as u64);
        }
    }

    #[test]
    fn the_number_of_different_header_values_is_limited() {
        let collector = HdrMetricsCollector::new(0, vec!["x-id".into()], false);
        let record = |value: String| {
            collector.record(&ExecutionResult {
                response_headers: Some(vec![("X-Id".into(), value)]),
                ..make_result(Duration::from_millis(1), None)
            });
        };
        (0..2 * MAX_HEADER_VALUES).for_each(|i| record(i.to_string()));
        let first = collector.snapshot().header_counts.remove("x-id").unwrap();
        assert_eq!(first.values.len(), MAX_HEADER_VALUES);
        assert_eq!(first.other, MAX_HEADER_VALUES as u64);

        // The same ones are counted in the next window.
        record("0".into());
        record("0".into());
        record("new".into());
        let second = collector.snapshot().header_counts.remove("x-id").unwrap();
        assert_eq!(second.values, [("0".to_string(), 2)].into());
        assert_eq!(second.other, 1);
    }

    #[test]
    fn long_header_values_are_cut_off() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "abc");
        assert_eq!(truncate("ab\u{e9}", 3), "ab");
    }

    #[test]
    fn the_wait_for_a_connection_is_latency_but_not_service_time() {
        let ms = Duration::from_millis;
        let collector = HdrMetricsCollector::new(0, vec![], false);
        let record = |wait, total, error| {
            let mut result = delayed(ms(50), ms(total));
            result.timing.connection_wait = ms(wait);
            result.error = error;
            collector.record(&result);
        };
        record(900, 1000, None);
        record(0, 100, None);
        // Given up after it had only waited.
        let gave_up = ClientError::PoolExhausted { limit: 1 };
        record(2000, 2000, Some(gave_up.into()));

        let snapshot = collector.snapshot();
        let max_ms = |h: &Histogram<u64>| (h.max() as f64 / 1e6).round() as i64;
        assert!((1050..=1060).contains(&max_ms(&snapshot.latency_histogram)));
        assert!((100..=101).contains(&max_ms(&snapshot.service_time_histogram)));
        assert_eq!(snapshot.service_time_histogram.len(), 2);
        assert_eq!(snapshot.counts.connection_wait_ns, 2_900_000_000);
        let expected = ConnectionWaits {
            max_ns: 2_000_000_000,
            longer_than_service: 2,
            service_sum_ns: 200_000_000,
        };
        assert_eq!(snapshot.connection_waits, expected);

        // The next window starts from zero, and windows can be merged.
        record(5, 6, None);
        let next = collector.snapshot();
        assert_eq!(next.connection_waits.max_ns, 5_000_000);
        let mut total = crate::AggregateMetrics::new();
        total.merge(&next);
        total.merge(&snapshot);
        let waits = total.connection_waits();
        assert_eq!(
            (waits.max_ns, waits.longer_than_service),
            (2_000_000_000, 3)
        );
        assert_eq!(waits.service_sum_ns, 201_000_000);
    }

    #[test]
    fn timeouts_count_towards_scheduling_delay_but_not_latency() {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        let mut result = delayed(Duration::from_millis(50), Duration::from_secs(1));
        result.error = Some(ExecutionError::Timeout);
        collector.record(&result);

        let snapshot = collector.snapshot();
        assert_eq!(snapshot.counts.timeouts, 1);
        assert!(snapshot.latency_histogram.is_empty());
        assert_eq!(snapshot.total_delay_sum_ns, 50_000_000);
    }

    #[test]
    fn snapshots_reuse_recycled_histograms() {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        // Use up the initial spare.
        let mut first = collector.snapshot();
        first.clear_histograms();
        assert!(collector.spares.borrow().is_empty());

        collector.recycle(first);
        assert_eq!(collector.spares.borrow().len(), 1);

        collector.record(&make_result(Duration::from_millis(1), None));
        let second = collector.snapshot();
        assert_eq!(second.latency_histogram.len(), 1);
        assert!(collector.spares.borrow().is_empty(), "spare was not used");
        assert!(collector.snapshot().latency_histogram.is_empty());
    }

    #[test]
    fn the_pool_of_spare_histograms_is_bounded() {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        let snapshots: Vec<_> = (0..3 * MAX_SPARES).map(|_| collector.snapshot()).collect();
        for snapshot in snapshots {
            collector.recycle(snapshot);
        }
        assert_eq!(collector.spares.borrow().len(), MAX_SPARES);
    }
}
