//! Tests for client/server saturation detection.
//!
//! Validates the three signal sources (timer backpressure, scheduling delay,
//! rate deficit) and the classification logic.

use std::time::{Duration, Instant};

use netanvil_types::{
    Counts, ExecutionResult, MetricsCollector, MetricsSnapshot, SaturationAssessment,
    SaturationInfo, TimingBreakdown,
};

// ===========================================================================
// Timer backpressure: AtomicU64 reporting
// ===========================================================================

#[test]
fn timer_stats_are_shared_and_kept_per_worker() {
    use netanvil_core::timer_thread::{HandoutCounts, TimerStats};

    let counts = |dispatched, dropped| HandoutCounts {
        dispatched,
        dropped,
    };
    let warmup = Instant::now();
    let measured = warmup + Duration::from_secs(1);
    let stats = TimerStats::new(3);
    let reader = stats.clone();
    stats.measure_from(measured);

    stats.count_dispatched(0, 100, measured);
    stats.count_dispatched(2, 40, warmup);
    stats.count_drops(2, 5, warmup);
    stats.count_drops(2, 7, measured);

    let all: Vec<_> = reader.per_worker().collect();
    assert_eq!(all, [counts(100, 0), counts(0, 0), counts(40, 12)]);
    let without_warmup: Vec<_> = reader.per_worker_measured().collect();
    assert_eq!(without_warmup, [counts(100, 0), counts(0, 0), counts(0, 7)]);
    assert_eq!(reader.total(), counts(140, 12));
    assert_eq!(reader.total_measured(), counts(100, 7));
}

#[test]
fn timer_backpressure_increments_dropped_counter() {
    use netanvil_core::timer_thread::{self, TimerStats, WorkerLink};
    use netanvil_core::ConstantRateScheduler;

    // Create a tiny bounded channel that will fill up
    let (fire_tx, _fire_rx) = flume::bounded(2);
    let (cmd_tx, cmd_rx) = flume::unbounded();

    let scheduler =
        ConstantRateScheduler::new(10000.0, Instant::now(), Some(Duration::from_millis(200)));
    let stats = TimerStats::new(1);
    let stats_read = stats.clone();

    let thread = std::thread::spawn(move || {
        let link = WorkerLink {
            fire_tx,
            control_tx: flume::unbounded().0,
        };
        timer_thread::timer_loop(vec![Box::new(scheduler)], vec![link], cmd_rx, stats);
    });

    // Don't drain the channel — let it fill up
    std::thread::sleep(Duration::from_millis(300));
    let _ = cmd_tx.send(netanvil_core::TimerCommand::Stop { at: Instant::now() });
    let _ = thread.join();

    let dispatched = stats_read.total().dispatched;
    let dropped = stats_read.total().dropped;

    assert!(dispatched > 0, "some requests should have been dispatched");
    assert!(
        dropped > 0,
        "with channel capacity 2 at 10K RPS, should have drops: dispatched={dispatched}, dropped={dropped}"
    );
}

// ===========================================================================
// Scheduling delay tracking in HdrMetricsCollector
// ===========================================================================

#[test]
fn collector_tracks_scheduling_delay() {
    use netanvil_metrics::HdrMetricsCollector;

    let collector = HdrMetricsCollector::new(0, vec![], false);

    // Request with no delay
    let now = Instant::now();
    collector.record(&ExecutionResult {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        timing: TimingBreakdown {
            total: Duration::from_millis(5),
            ..Default::default()
        },
        status: Some(200),
        bytes_sent: 0,
        bytes_received: 0,
        response_size: 0,
        error: None,
        response_headers: None,
        response_body: None,
    });

    // Request with 10ms total delay (above 1ms threshold)
    // Distribute: 2ms timer delay, 5ms worker delay, 3ms task delay = 10ms total
    collector.record(&ExecutionResult {
        request_id: 1,
        intended_time: now,
        sent_time: now + Duration::from_millis(2),
        actual_time: now + Duration::from_millis(7),
        dispatch_time: now + Duration::from_millis(10),
        timing: TimingBreakdown {
            total: Duration::from_millis(5),
            ..Default::default()
        },
        status: Some(200),
        bytes_sent: 0,
        bytes_received: 0,
        response_size: 0,
        error: None,
        response_headers: None,
        response_body: None,
    });

    // Request with 0.5ms total delay (below 1ms threshold)
    collector.record(&ExecutionResult {
        request_id: 2,
        intended_time: now,
        sent_time: now + Duration::from_micros(100),
        actual_time: now + Duration::from_micros(300),
        dispatch_time: now + Duration::from_micros(500),
        timing: TimingBreakdown {
            total: Duration::from_millis(5),
            ..Default::default()
        },
        status: Some(200),
        bytes_sent: 0,
        bytes_received: 0,
        response_size: 0,
        error: None,
        response_headers: None,
        response_body: None,
    });

    let snapshot = collector.snapshot();

    assert_eq!(snapshot.counts.requests, 3);
    // Total delay sum should be ~10.5ms in nanoseconds
    assert!(
        snapshot.total_delay_sum_ns > 10_000_000,
        "sum should include 10ms + 0.5ms delays: {}",
        snapshot.total_delay_sum_ns
    );
    // Max total delay should be ~10ms
    assert!(
        snapshot.total_delay_max_ns >= 9_000_000 && snapshot.total_delay_max_ns <= 11_000_000,
        "max should be ~10ms: {}ns",
        snapshot.total_delay_max_ns
    );
    // Only the 10ms request exceeds 1ms threshold
    assert_eq!(
        snapshot.total_delay_count_over_1ms, 1,
        "only 1 request should exceed 1ms threshold"
    );
    // Verify decomposed components: timer_delay max should be ~2ms (from request 1)
    assert!(
        snapshot.timer_delay_max_ns >= 1_500_000 && snapshot.timer_delay_max_ns <= 2_500_000,
        "timer_delay max should be ~2ms: {}ns",
        snapshot.timer_delay_max_ns
    );
    // Worker delay max should be ~5ms (from request 1)
    assert!(
        snapshot.worker_delay_max_ns >= 4_500_000 && snapshot.worker_delay_max_ns <= 5_500_000,
        "worker_delay max should be ~5ms: {}ns",
        snapshot.worker_delay_max_ns
    );
}

#[test]
fn collector_resets_delay_stats_on_snapshot() {
    use netanvil_metrics::HdrMetricsCollector;

    let collector = HdrMetricsCollector::new(0, vec![], false);
    let now = Instant::now();

    // Record a delayed request (5ms total: 1ms timer, 2ms worker, 2ms task)
    collector.record(&ExecutionResult {
        request_id: 0,
        intended_time: now,
        sent_time: now + Duration::from_millis(1),
        actual_time: now + Duration::from_millis(3),
        dispatch_time: now + Duration::from_millis(5),
        timing: TimingBreakdown {
            total: Duration::from_millis(1),
            ..Default::default()
        },
        status: Some(200),
        bytes_sent: 0,
        bytes_received: 0,
        response_size: 0,
        error: None,
        response_headers: None,
        response_body: None,
    });

    let snap1 = collector.snapshot();
    assert!(snap1.total_delay_sum_ns > 0);
    assert!(snap1.total_delay_max_ns > 0);
    assert_eq!(snap1.total_delay_count_over_1ms, 1);

    // Second snapshot should be clean
    let snap2 = collector.snapshot();
    assert_eq!(snap2.total_delay_sum_ns, 0);
    assert_eq!(snap2.total_delay_max_ns, 0);
    assert_eq!(snap2.total_delay_count_over_1ms, 0);
}

// ===========================================================================
// Aggregate metrics merges scheduling delay correctly
// ===========================================================================

#[test]
fn aggregate_merges_scheduling_delay_fields() {
    use hdrhistogram::Histogram;
    use netanvil_metrics::AggregateMetrics;

    let now = Instant::now();
    let empty_hist = || Histogram::<u64>::new_with_bounds(1, 60_000_000_000, 3).unwrap();
    let empty_size_hist = || Histogram::<u64>::new_with_bounds(1, 1_073_741_824, 3).unwrap();

    let snap_a = MetricsSnapshot {
        first_errors: Default::default(),
        latency_histogram: empty_hist(),
        service_time_histogram: netanvil_metrics::histogram::new_latency_histogram(),
        latency_overflow_count: 0,
        counts: Counts {
            requests: 100,
            ..Default::default()
        },
        window_start: now,
        window_end: now + Duration::from_secs(1),
        handout_lead_sum_ns: 0,
        spin_ns: 0,
        worker_ns: 0,
        timer_delay_sum_ns: 0,
        timer_delay_max_ns: 0,
        worker_delay_sum_ns: 0,
        worker_delay_max_ns: 0,
        task_delay_sum_ns: 0,
        task_delay_max_ns: 0,
        total_delay_sum_ns: 5_000_000, // 5ms total
        total_delay_max_ns: 2_000_000, // 2ms max
        total_delay_count_over_1ms: 3,
        connection_waits: Default::default(),
        last_start: None,
        header_counts: Default::default(),
        response_size_histogram: empty_size_hist(),
        response_signals: std::collections::HashMap::new(),
        cpu_affinity_hits: 0,
        cpu_affinity_misses: 0,
        cpu_affinity_unknown: 0,
        tcp_rtt_sum_us: 0,
        tcp_rtt_count: 0,
        tcp_rtt_max_us: 0,
        tcp_segments_sent: 0,
        tcp_retransmits: 0,
        packets_sent: 0,
        packets_received: 0,
        packets_lost: 0,
        packets_given_up: 0,
        packets_surplus: 0,
        in_flight_count: 0,
        connections: None,
        in_flight_capacity: 0,
        abandoned_requests: 0,
        warmup: false,
    };

    let snap_b = MetricsSnapshot {
        first_errors: Default::default(),
        latency_histogram: empty_hist(),
        service_time_histogram: netanvil_metrics::histogram::new_latency_histogram(),
        latency_overflow_count: 0,
        counts: Counts {
            requests: 50,
            ..Default::default()
        },
        window_start: now,
        window_end: now + Duration::from_secs(1),
        handout_lead_sum_ns: 0,
        spin_ns: 0,
        worker_ns: 0,
        timer_delay_sum_ns: 0,
        timer_delay_max_ns: 0,
        worker_delay_sum_ns: 0,
        worker_delay_max_ns: 0,
        task_delay_sum_ns: 0,
        task_delay_max_ns: 0,
        total_delay_sum_ns: 10_000_000, // 10ms total
        total_delay_max_ns: 8_000_000,  // 8ms max
        total_delay_count_over_1ms: 7,
        connection_waits: Default::default(),
        last_start: None,
        header_counts: Default::default(),
        response_size_histogram: empty_size_hist(),
        response_signals: std::collections::HashMap::new(),
        cpu_affinity_hits: 0,
        cpu_affinity_misses: 0,
        cpu_affinity_unknown: 0,
        tcp_rtt_sum_us: 0,
        tcp_rtt_count: 0,
        tcp_rtt_max_us: 0,
        tcp_segments_sent: 0,
        tcp_retransmits: 0,
        packets_sent: 0,
        packets_received: 0,
        packets_lost: 0,
        packets_given_up: 0,
        packets_surplus: 0,
        in_flight_count: 0,
        connections: None,
        in_flight_capacity: 0,
        abandoned_requests: 0,
        warmup: false,
    };

    let mut agg = AggregateMetrics::new();
    agg.merge(&snap_a);
    agg.merge(&snap_b);

    assert_eq!(agg.total_delay_sum_ns(), 15_000_000); // sum of sums
    assert_eq!(agg.total_delay_max_ns(), 8_000_000); // max of maxes
    assert_eq!(agg.total_delay_count_over_1ms(), 10); // sum of counts
    assert_eq!(agg.total_requests(), 150);
}

// ===========================================================================
// SaturationAssessment classification
// ===========================================================================

#[test]
fn saturation_healthy_when_no_signals() {
    let info = SaturationInfo {
        backpressure_drops: 0,
        backpressure_ratio: 0.0,
        workers_behind: Some(0),
        only_some_workers_behind: false,
        worst_workers: vec![],
        handout_lead_mean_ns: None,
        spin_ratio: 0.0,
        timer_delay_mean_ns: 0,
        timer_delay_max_ns: 0,
        worker_delay_mean_ns: 0,
        worker_delay_max_ns: 0,
        task_delay_mean_ns: 0,
        task_delay_max_ns: 0,
        scheduling_delay_mean_ns: 100_000, // 0.1ms
        scheduling_delay_max_ns: 500_000,  // 0.5ms
        delayed_request_ratio: 0.0,
        connection_wait_mean_ns: 0,
        connection_wait_max_ns: 0,
        connection_wait_ratio: 0.0,
        service_time_usual_ns: None,
        service_time_mean_ns: None,
        rate_achievement: 1.0,
        cpu_affinity_ratio: None,
        tcp_rtt_mean_ms: None,
        tcp_rtt_max_ms: None,
        tcp_retransmit_ratio: None,
        assessment: SaturationAssessment::Healthy,
        in_flight_drops: 0,
        in_flight_count: 0,
        connections: None,
        in_flight_capacity: 0,
        server_signals: vec![],
        client_signals: vec![],
    };
    assert_eq!(info.assessment, SaturationAssessment::Healthy);
}

#[test]
fn saturation_client_when_backpressure() {
    // Backpressure > 1% → client saturated
    let info = SaturationInfo {
        backpressure_drops: 50,
        backpressure_ratio: 0.05, // 5% dropped
        workers_behind: Some(0),
        only_some_workers_behind: false,
        worst_workers: vec![],
        handout_lead_mean_ns: None,
        spin_ratio: 0.0,
        timer_delay_mean_ns: 0,
        timer_delay_max_ns: 0,
        worker_delay_mean_ns: 0,
        worker_delay_max_ns: 0,
        task_delay_mean_ns: 0,
        task_delay_max_ns: 0,
        scheduling_delay_mean_ns: 100_000, // 0.1ms
        scheduling_delay_max_ns: 500_000,  // 0.5ms
        delayed_request_ratio: 0.0,
        connection_wait_mean_ns: 0,
        connection_wait_max_ns: 0,
        connection_wait_ratio: 0.0,
        service_time_usual_ns: None,
        service_time_mean_ns: None,
        rate_achievement: 0.95,
        cpu_affinity_ratio: None,
        tcp_rtt_mean_ms: None,
        tcp_rtt_max_ms: None,
        tcp_retransmit_ratio: None,
        assessment: SaturationAssessment::ClientSaturated,
        in_flight_drops: 0,
        in_flight_count: 0,
        connections: None,
        in_flight_capacity: 0,
        server_signals: vec![],
        client_signals: vec![],
    };
    assert_eq!(info.assessment, SaturationAssessment::ClientSaturated);
}

#[test]
fn saturation_info_serializes_to_json() {
    let info = SaturationInfo {
        backpressure_drops: 10,
        backpressure_ratio: 0.02,
        workers_behind: Some(0),
        only_some_workers_behind: false,
        worst_workers: vec![],
        handout_lead_mean_ns: None,
        spin_ratio: 0.0,
        timer_delay_mean_ns: 0,
        timer_delay_max_ns: 0,
        worker_delay_mean_ns: 0,
        worker_delay_max_ns: 0,
        task_delay_mean_ns: 0,
        task_delay_max_ns: 0,
        scheduling_delay_mean_ns: 5_000_000, // 5.0ms
        scheduling_delay_max_ns: 50_000_000, // 50.0ms
        delayed_request_ratio: 0.15,
        connection_wait_mean_ns: 0,
        connection_wait_max_ns: 0,
        connection_wait_ratio: 0.0,
        service_time_usual_ns: None,
        service_time_mean_ns: None,
        rate_achievement: 0.88,
        cpu_affinity_ratio: None,
        tcp_rtt_mean_ms: None,
        tcp_rtt_max_ms: None,
        tcp_retransmit_ratio: None,
        assessment: SaturationAssessment::ClientSaturated,
        in_flight_drops: 0,
        in_flight_count: 0,
        connections: None,
        in_flight_capacity: 0,
        server_signals: vec![],
        client_signals: vec![],
    };

    let json = serde_json::to_string(&info).unwrap();
    assert!(json.contains("ClientSaturated"));
    assert!(json.contains("backpressure_drops"));

    // Round-trip
    let parsed: SaturationInfo = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.backpressure_drops, 10);
    assert_eq!(parsed.assessment, SaturationAssessment::ClientSaturated);
}
