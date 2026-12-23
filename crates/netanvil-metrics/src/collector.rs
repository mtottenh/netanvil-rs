use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::Instant;

use base64::prelude::{Engine, BASE64_STANDARD as BASE64};
use hdrhistogram::Histogram;
use netanvil_types::config::ResponseSignalConfig;
use netanvil_types::metrics::ResponseSignalAccumulator;
use netanvil_types::{
    ExecutionError, ExecutionResult, GenerateError, MetricsCollector, MetricsSnapshot,
    NoopPacketSource, PacketCounterSource,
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
    total_requests: Cell<u64>,
    total_errors: Cell<u64>,
    bytes_sent: Cell<u64>,
    bytes_received: Cell<u64>,
    window_start: Cell<Instant>,
    /// HTTP status codes >= this threshold count as errors.
    /// 0 means only transport errors count (error field set).
    error_status_threshold: u16,
    // Decomposed scheduling delay tracking (per-window, reset on snapshot).
    timer_lag_sum_ns: Cell<u64>,
    timer_lag_max_ns: Cell<u64>,
    channel_transit_sum_ns: Cell<u64>,
    channel_transit_max_ns: Cell<u64>,
    dispatch_gap_sum_ns: Cell<u64>,
    dispatch_gap_max_ns: Cell<u64>,
    total_delay_sum_ns: Cell<u64>,
    total_delay_max_ns: Cell<u64>,
    total_delay_count_over_1ms: Cell<u64>,
    /// Response header names to track value distributions for.
    tracked_headers: Vec<String>,
    /// Per-header value counts: header_name -> (header_value -> count).
    header_counts: RefCell<HashMap<String, HashMap<String, u64>>>,
    /// Whether MD5 body checking is enabled.
    md5_check_enabled: bool,
    /// Number of MD5 mismatches in this window.
    md5_mismatches: Cell<u64>,
    /// Response signal extraction configs.
    response_signal_configs: Vec<ResponseSignalConfig>,
    /// Per-signal accumulators for the current window.
    response_signal_accumulators: RefCell<HashMap<String, ResponseSignalAccumulator>>,
    /// Shared CPU affinity counters. Written by the HTTP executor, drained
    /// by snapshot(). None when health sampling is disabled.
    affinity_counters: Option<std::rc::Rc<crate::health::CpuAffinityCounters>>,
    /// Shared TCP health counters. Written by the HTTP executor, drained
    /// by snapshot(). None when health sampling is disabled.
    tcp_health_counters: Option<std::rc::Rc<crate::health::TcpHealthCounters>>,
    /// Protocol-level packet counter source (UDP loss, TCP_INFO, etc.).
    packet_source: P,
    /// Requests that completed due to timeout. Tracked separately because
    /// timeout "latency" (= timeout duration) is not real server response
    /// time and should not contaminate the latency histogram.
    timeout_count: Cell<u64>,
    /// Generator failures in this window.
    generator_errors: Cell<u64>,
    /// Generator failures since the start, which paces their logging.
    generator_errors_total: Cell<u64>,
}

impl HdrMetricsCollector {
    /// Create a new collector with no packet counter source.
    pub fn new(
        error_status_threshold: u16,
        tracked_headers: Vec<String>,
        md5_check_enabled: bool,
    ) -> Self {
        Self::with_signal_configs(
            error_status_threshold,
            tracked_headers,
            md5_check_enabled,
            vec![],
        )
    }

    /// Create a collector with response signal extraction (no packet source).
    pub fn with_signal_configs(
        error_status_threshold: u16,
        tracked_headers: Vec<String>,
        md5_check_enabled: bool,
        response_signal_configs: Vec<ResponseSignalConfig>,
    ) -> Self {
        Self::with_packet_source(
            error_status_threshold,
            tracked_headers,
            md5_check_enabled,
            response_signal_configs,
            NoopPacketSource,
        )
    }
}

impl<P: PacketCounterSource> HdrMetricsCollector<P> {
    /// Create a collector with a protocol-specific packet counter source.
    pub fn with_packet_source(
        error_status_threshold: u16,
        tracked_headers: Vec<String>,
        md5_check_enabled: bool,
        response_signal_configs: Vec<ResponseSignalConfig>,
        packet_source: P,
    ) -> Self {
        Self {
            window: RefCell::new(WindowHistograms::new()),
            spares: RefCell::new(vec![WindowHistograms::new()]),
            latency_overflow_count: Cell::new(0),
            total_requests: Cell::new(0),
            total_errors: Cell::new(0),
            bytes_sent: Cell::new(0),
            bytes_received: Cell::new(0),
            window_start: Cell::new(Instant::now()),
            error_status_threshold,
            timer_lag_sum_ns: Cell::new(0),
            timer_lag_max_ns: Cell::new(0),
            channel_transit_sum_ns: Cell::new(0),
            channel_transit_max_ns: Cell::new(0),
            dispatch_gap_sum_ns: Cell::new(0),
            dispatch_gap_max_ns: Cell::new(0),
            total_delay_sum_ns: Cell::new(0),
            total_delay_max_ns: Cell::new(0),
            total_delay_count_over_1ms: Cell::new(0),
            tracked_headers,
            header_counts: RefCell::new(HashMap::new()),
            md5_check_enabled,
            md5_mismatches: Cell::new(0),
            response_signal_configs,
            response_signal_accumulators: RefCell::new(HashMap::new()),
            affinity_counters: None,
            tcp_health_counters: None,
            packet_source,
            timeout_count: Cell::new(0),
            generator_errors: Cell::new(0),
            generator_errors_total: Cell::new(0),
        }
    }
}

impl<P: PacketCounterSource> HdrMetricsCollector<P> {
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
        let timer_lag_ns = result
            .sent_time
            .saturating_duration_since(result.intended_time)
            .as_nanos() as u64;
        let channel_transit_ns = result
            .actual_time
            .saturating_duration_since(result.sent_time)
            .as_nanos() as u64;
        let dispatch_gap_ns = result
            .dispatch_time
            .saturating_duration_since(result.actual_time)
            .as_nanos() as u64;
        let total_delay_ns = result
            .dispatch_time
            .saturating_duration_since(result.intended_time)
            .as_nanos() as u64;

        self.timer_lag_sum_ns
            .set(self.timer_lag_sum_ns.get() + timer_lag_ns);
        if timer_lag_ns > self.timer_lag_max_ns.get() {
            self.timer_lag_max_ns.set(timer_lag_ns);
        }
        self.channel_transit_sum_ns
            .set(self.channel_transit_sum_ns.get() + channel_transit_ns);
        if channel_transit_ns > self.channel_transit_max_ns.get() {
            self.channel_transit_max_ns.set(channel_transit_ns);
        }
        self.dispatch_gap_sum_ns
            .set(self.dispatch_gap_sum_ns.get() + dispatch_gap_ns);
        if dispatch_gap_ns > self.dispatch_gap_max_ns.get() {
            self.dispatch_gap_max_ns.set(dispatch_gap_ns);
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

/// Errors that are counted, but whose duration says nothing about the target.
///
/// The "latency" of a timeout is the configured limit. Recording it would
/// corrupt p99 with 30-second sentinel values. A request that failed before it
/// was sent tends to fail within microseconds, which would make a target that
/// refuses connections look fast.
fn has_no_latency(error: &ExecutionError) -> bool {
    error.is_timeout() || error.failed_before_send()
}

impl<P: PacketCounterSource> MetricsCollector for HdrMetricsCollector<P> {
    fn record(&self, result: &ExecutionResult) {
        self.total_requests.set(self.total_requests.get() + 1);
        let total_delay_ns = self.record_scheduling_delay(result);

        // Traffic counts whatever came of the request, e.g. the part of a
        // response that arrived before a timeout.
        self.bytes_sent
            .set(self.bytes_sent.get() + result.bytes_sent);
        self.bytes_received
            .set(self.bytes_received.get() + result.response_size);

        if result
            .error
            .as_ref()
            .is_some_and(ExecutionError::is_timeout)
        {
            self.timeout_count.set(self.timeout_count.get() + 1);
        }
        if result.error.as_ref().is_some_and(has_no_latency) {
            self.total_errors.set(self.total_errors.get() + 1);
            // Skip the histograms.
            return;
        }

        // Count as error if: transport error, OR HTTP status >= threshold
        let is_error = result.error.is_some()
            || (self.error_status_threshold > 0
                && result
                    .status
                    .is_some_and(|s| s >= self.error_status_threshold));

        if is_error {
            self.total_errors.set(self.total_errors.get() + 1);
        }

        // One sample per request in each histogram. The response time starts at
        // the intended send time, so a request that had to wait in the client
        // counts with that wait, exactly once.
        let service_ns = result.timing.total.as_nanos().min(u64::MAX as u128) as u64;
        let response_ns = total_delay_ns.saturating_add(service_ns);
        if response_ns > MAX_LATENCY_NS {
            self.latency_overflow_count
                .set(self.latency_overflow_count.get() + 1);
        }
        {
            let mut window = self.window.borrow_mut();
            window.response_time.saturating_record(response_ns.max(1));
            window.service_time.saturating_record(service_ns.max(1));
            if result.response_size > 0 {
                window.size.saturating_record(result.response_size);
            }
        }

        // Track response header value distributions
        if !self.tracked_headers.is_empty() {
            if let Some(ref headers) = result.response_headers {
                let mut counts = self.header_counts.borrow_mut();
                for tracked in &self.tracked_headers {
                    for (name, value) in headers {
                        if name.eq_ignore_ascii_case(tracked) {
                            let entry = counts.entry(tracked.clone()).or_default();
                            *entry.entry(value.clone()).or_insert(0) += 1;
                        }
                    }
                }
            }
        }

        // Extract numeric signals from response headers
        if !self.response_signal_configs.is_empty() {
            if let Some(ref headers) = result.response_headers {
                let mut accumulators = self.response_signal_accumulators.borrow_mut();
                for config in &self.response_signal_configs {
                    for (name, value) in headers {
                        if name.eq_ignore_ascii_case(&config.header) {
                            if let Ok(v) = value.parse::<f64>() {
                                let acc = accumulators
                                    .entry(config.signal_name().to_string())
                                    .or_default();
                                acc.sum += v;
                                acc.count += 1;
                                if v > acc.max {
                                    acc.max = v;
                                }
                                acc.last = v;
                            }
                        }
                    }
                }
            }
        }

        // MD5 body verification
        if self.md5_check_enabled {
            if let Some(ref body) = result.response_body {
                if let Some(ref headers) = result.response_headers {
                    // Look for Content-MD5 header
                    let expected_md5 = headers.iter().find_map(|(k, v)| {
                        if k.eq_ignore_ascii_case("content-md5") {
                            Some(v.as_str())
                        } else {
                            None
                        }
                    });
                    if let Some(expected) = expected_md5 {
                        let digest = md5::compute(body);
                        // Base64 by the standard, but some servers send hex.
                        let matches = BASE64.encode(*digest) == expected
                            || format!("{digest:x}").eq_ignore_ascii_case(expected);
                        if !matches {
                            self.md5_mismatches.set(self.md5_mismatches.get() + 1);
                        }
                    }
                }
            }
        }
    }

    fn record_generator_error(&self, error: &GenerateError) {
        self.generator_errors.set(self.generator_errors.get() + 1);
        let total = self.generator_errors_total.get() + 1;
        self.generator_errors_total.set(total);
        // A broken generator tends to fail on every request, so log at
        // exponentially growing intervals.
        if total.is_power_of_two() {
            tracing::error!(%error, total, "generate() failed; no request was sent");
        }
    }

    fn flush_outstanding(&self) {
        self.packet_source.flush_outstanding();
    }

    fn forget_outstanding(&self) {
        self.packet_source.forget_outstanding();
    }

    fn snapshot(&self) -> MetricsSnapshot {
        let now = Instant::now();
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
            total_requests: self.total_requests.get(),
            total_errors: self.total_errors.get(),
            bytes_sent: self.bytes_sent.get(),
            bytes_received: self.bytes_received.get(),
            window_start: self.window_start.get(),
            window_end: now,
            timer_lag_sum_ns: self.timer_lag_sum_ns.get(),
            timer_lag_max_ns: self.timer_lag_max_ns.get(),
            channel_transit_sum_ns: self.channel_transit_sum_ns.get(),
            channel_transit_max_ns: self.channel_transit_max_ns.get(),
            dispatch_gap_sum_ns: self.dispatch_gap_sum_ns.get(),
            dispatch_gap_max_ns: self.dispatch_gap_max_ns.get(),
            total_delay_sum_ns: self.total_delay_sum_ns.get(),
            total_delay_max_ns: self.total_delay_max_ns.get(),
            total_delay_count_over_1ms: self.total_delay_count_over_1ms.get(),
            header_value_counts: self.header_counts.take(),
            response_size_histogram: window.size,
            md5_mismatches: self.md5_mismatches.get(),
            response_signals: self.response_signal_accumulators.take(),
            cpu_affinity_hits: aff_hits,
            cpu_affinity_misses: aff_misses,
            cpu_affinity_unknown: aff_unknown,
            tcp_rtt_sum_us: tcp_snap.rtt_sum_us,
            tcp_rtt_count: tcp_snap.rtt_count,
            tcp_rtt_max_us: tcp_snap.rtt_max_us,
            tcp_retransmits: tcp_snap.retransmits,
            tcp_lost: tcp_snap.lost,
            packets_sent: pkt_deltas.sent,
            packets_received: pkt_deltas.received,
            packets_lost: pkt_deltas.lost,
            packets_given_up: pkt_deltas.given_up,
            timeout_count: self.timeout_count.get(),
            generator_errors: self.generator_errors.take(),
            // Stamped by the I/O worker before sending
            in_flight_drops: 0,
            in_flight_count: 0,
            in_flight_capacity: 0,
            abandoned_requests: 0,
            warmup: false,
        };

        // Reset for next window
        self.total_requests.set(0);
        self.total_errors.set(0);
        self.bytes_sent.set(0);
        self.bytes_received.set(0);
        self.window_start.set(now);
        self.timer_lag_sum_ns.set(0);
        self.timer_lag_max_ns.set(0);
        self.channel_transit_sum_ns.set(0);
        self.channel_transit_max_ns.set(0);
        self.dispatch_gap_sum_ns.set(0);
        self.dispatch_gap_max_ns.set(0);
        self.total_delay_sum_ns.set(0);
        self.total_delay_max_ns.set(0);
        self.total_delay_count_over_1ms.set(0);
        self.md5_mismatches.set(0);
        self.timeout_count.set(0);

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
    use netanvil_types::TimingBreakdown;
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
        assert_eq!(snapshot.total_requests, 100);
        assert_eq!(snapshot.total_errors, 0);
        assert_eq!(snapshot.bytes_received, 100 * 1024);

        // After snapshot, counters are reset
        let snapshot2 = collector.snapshot();
        assert_eq!(snapshot2.total_requests, 0);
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
        assert_eq!((snapshot.total_requests, snapshot.total_errors), (4, 4));
        assert_eq!(snapshot.timeout_count, 1);
        assert!(snapshot.latency_histogram.is_empty());
        assert!(snapshot.service_time_histogram.is_empty());
        // Bytes that did arrive are traffic all the same.
        assert_eq!(snapshot.bytes_received, 4 * 1024);

        // It was sent, and the time to the broken response is real.
        let broken = ExecutionError::Protocol("not a response".into());
        collector.record(&make_result(Duration::from_millis(10), Some(broken)));
        assert_eq!(collector.snapshot().latency_histogram.len(), 1);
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
        assert_eq!(snapshot.total_requests, 3);
        assert_eq!(snapshot.total_errors, 1);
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
            assert_eq!(collector.snapshot().md5_mismatches, expected, "{md5}");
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
    fn timeouts_count_towards_scheduling_delay_but_not_latency() {
        let collector = HdrMetricsCollector::new(0, vec![], false);
        let mut result = delayed(Duration::from_millis(50), Duration::from_secs(1));
        result.error = Some(ExecutionError::Timeout);
        collector.record(&result);

        let snapshot = collector.snapshot();
        assert_eq!(snapshot.timeout_count, 1);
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
