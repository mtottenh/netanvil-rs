//! What the leader tells its rate controller. Uses mock nodes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use netanvil_core::{build_rate_controller, Clock, ControlTiming, TestClock};
use netanvil_distributed::node_window::NodeWindows;
use netanvil_distributed::DistributedCoordinator;
use netanvil_types::{
    ControllerInfo, ControllerType, HoldCommand, MetricsFetcher, MetricsSummary, NetAnvilError,
    NodeCommander, NodeDiscovery, NodeId, NodeInfo, NodeState, RateController, RateDecision,
    RemoteMetrics, TestConfig,
};

struct OneNode;

impl NodeDiscovery for OneNode {
    async fn discover(&self) -> Vec<NodeInfo> {
        vec![NodeInfo {
            id: NodeId("a".into()),
            addr: "127.0.0.1:0".into(),
            cores: 1,
            state: NodeState::Idle,
        }]
    }
    fn mark_failed(&self, _: &NodeId) {}
}

/// Requests complete, but no latency was recorded.
struct NoLatency;

impl MetricsFetcher for NoLatency {
    async fn fetch_metrics(&self, node: &NodeInfo) -> Option<RemoteMetrics> {
        Some(RemoteMetrics {
            node_id: node.id.clone(),
            current_rps: 100.0,
            target_rps: 100.0,
            total_requests: 100,
            total_errors: 0,
            error_rate: 0.0,
            latency_p50_ms: 0.0,
            latency_p90_ms: 0.0,
            latency_p99_ms: 0.0,
            timeout_count: 0,
            generator_errors: 0,
            in_flight_drops: 0,
            in_flight_count: 0,
            in_flight_capacity: 0,
        })
    }
}

struct NoCommands;

impl NodeCommander for NoCommands {
    async fn start_test(&self, _: &NodeInfo, _: &TestConfig) -> Result<(), NetAnvilError> {
        Ok(())
    }
    async fn set_rate(&self, _: &NodeInfo, _: f64) -> Result<(), NetAnvilError> {
        Ok(())
    }
    async fn stop_test(&self, _: &NodeInfo) -> Result<(), NetAnvilError> {
        Ok(())
    }
}

#[derive(Default)]
struct Seen {
    summaries: Vec<MetricsSummary>,
    resumed_from: Vec<f64>,
}

struct Recorder(Arc<Mutex<Seen>>);

impl RateController for Recorder {
    fn update(&mut self, summary: &MetricsSummary) -> RateDecision {
        self.0.lock().unwrap().summaries.push(summary.clone());
        RateDecision { target_rps: 100.0 }
    }
    fn current_rate(&self) -> f64 {
        100.0
    }
    fn resume_from(&mut self, rps: f64) {
        self.0.lock().unwrap().resumed_from.push(rps);
    }
    fn controller_info(&self) -> ControllerInfo {
        ControllerInfo {
            controller_type: ControllerType::Static,
            current_rps: 100.0,
            editable_actions: vec![],
            params: serde_json::Value::Null,
        }
    }
    fn apply_update(
        &mut self,
        _: &str,
        _: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        Err("no actions".into())
    }
}

#[test]
fn leader_passes_on_signals_gaps_and_held_rates() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let config = TestConfig {
        duration: Duration::from_millis(300),
        control_interval: Duration::from_millis(10),
        ..Default::default()
    };
    let mut leader = DistributedCoordinator::new(
        OneNode,
        NoLatency,
        NoCommands,
        config,
        Box::new(Recorder(seen.clone())),
    );
    let (signal_tx, signal_rx) = flume::unbounded();
    let (hold_tx, hold_rx) = flume::unbounded();
    leader.set_signal_push_rx(signal_rx);
    leader.set_hold_command_rx(hold_rx);
    signal_tx.send(("load".to_string(), 80.0)).unwrap();
    let mut ticks = 0;
    leader.on_progress(move |_| {
        ticks += 1;
        match ticks {
            5 => hold_tx.send(HoldCommand::Hold(700.0)).unwrap(),
            8 => hold_tx.send(HoldCommand::Release).unwrap(),
            _ => {}
        }
    });
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(leader.run())
        .unwrap();

    let seen = seen.lock().unwrap();
    assert!(seen.summaries.len() >= 8, "{}", seen.summaries.len());
    for summary in &seen.summaries {
        // Pushed once, and current on every tick.
        assert_eq!(summary.external_signals, vec![("load".to_string(), 80.0)]);
        // 0 from an agent means that nothing was measured.
        assert_eq!(summary.latency_p99_ns, None);
        assert_eq!(summary.throughput_recv_bps, None);
    }
    assert_eq!(seen.resumed_from, vec![700.0]);
}

/// Nodes `a` and `b`; `b` stops answering after its fifth report.
#[derive(Clone, Default)]
struct TwoNodes {
    b_failed: Arc<Mutex<bool>>,
    reports: Arc<AtomicU64>,
}

impl NodeDiscovery for TwoNodes {
    async fn discover(&self) -> Vec<NodeInfo> {
        let mut names = vec!["a"];
        if !*self.b_failed.lock().unwrap() {
            names.push("b");
        }
        names
            .into_iter()
            .map(|name| NodeInfo {
                id: NodeId(name.into()),
                addr: "127.0.0.1:0".into(),
                cores: 1,
                state: NodeState::Idle,
            })
            .collect()
    }
    fn mark_failed(&self, id: &NodeId) {
        assert_eq!(id.0, "b");
        *self.b_failed.lock().unwrap() = true;
    }
}

impl MetricsFetcher for TwoNodes {
    async fn fetch_metrics(&self, node: &NodeInfo) -> Option<RemoteMetrics> {
        // `a` completes 10 requests per report without errors, `b` 10 that fail.
        let is_a = node.id.0 == "a";
        let n = if is_a {
            self.reports.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            self.reports.load(Ordering::Relaxed)
        };
        (is_a || n <= 5).then(|| report(&node.id.0, n * 10, if is_a { 0 } else { n * 10 }))
    }
}

fn report(id: &str, requests: u64, timeouts: u64) -> RemoteMetrics {
    RemoteMetrics {
        node_id: NodeId(id.into()),
        current_rps: 100.0,
        target_rps: 100.0,
        total_requests: requests,
        total_errors: timeouts,
        error_rate: timeouts as f64 / requests.max(1) as f64,
        latency_p50_ms: 10.0,
        latency_p90_ms: 10.0,
        latency_p99_ms: 10.0,
        timeout_count: timeouts,
        generator_errors: 0,
        in_flight_drops: 0,
        in_flight_count: 3,
        in_flight_capacity: 100,
    }
}

#[test]
fn the_controller_sees_windows_of_the_live_nodes() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let nodes = TwoNodes::default();
    let config = TestConfig {
        duration: Duration::from_millis(300),
        control_interval: Duration::from_millis(10),
        ..Default::default()
    };
    let mut leader = DistributedCoordinator::new(
        nodes.clone(),
        nodes,
        NoCommands,
        config,
        Box::new(Recorder(seen.clone())),
    );
    let result = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(leader.run())
        .unwrap();

    let seen = seen.lock().unwrap();
    assert!(seen.summaries.len() > 8, "{}", seen.summaries.len());
    for (i, summary) in seen.summaries.iter().enumerate() {
        let (requests, failed, in_flight) = if i < 5 { (20, 10, 6) } else { (10, 0, 3) };
        assert_eq!(summary.total_requests, requests, "window {i}");
        assert_eq!(summary.total_errors, failed, "window {i}");
        assert_eq!(summary.timeout_count, failed, "window {i}");
        assert_eq!(summary.in_flight, Some(in_flight), "window {i}");
        assert!(summary.window_duration >= Duration::from_millis(5));
    }
    // The result covers the whole test and every node.
    assert_eq!(result.total_errors, 50);
    assert_eq!(result.nodes.len(), 2);
    assert!(result.total_requests >= 130, "{}", result.total_requests);
}

#[test]
fn one_burst_of_timeouts_is_recovered_from_and_a_stall_is_not_missed() {
    let clock = Arc::new(TestClock::new());
    let interval = Duration::from_secs(3);
    let rate = serde_json::from_value(serde_json::json!({ "Adaptive": {
        "bounds": { "min_rps": 1.0, "max_rps": 1000.0 },
        "initial_rps": 200.0,
        "constraints": [
            { "type": "Threshold", "id": "timeout", "metric": "TimeoutFraction",
              "threshold": 0.01 },
            { "type": "Threshold", "id": "latency", "metric": "LatencyP99",
              "threshold": 100.0 },
        ],
    } }))
    .unwrap();
    let timing = ControlTiming {
        control_interval: interval,
        metrics_delay: interval * 2,
        request_timeout: Duration::from_secs(30),
        test_duration: Duration::from_secs(60),
    };
    let mut controller =
        build_rate_controller(&rate, &timing, clock.now(), clock.clone(), None).unwrap();
    let mut windows = NodeWindows::default();
    let (mut requests, mut timeouts) = (0, 0);
    let mut run = |secs: u32, answering: bool, failing: f64| {
        for _ in 0..secs / 3 {
            if answering {
                let completed = (controller.current_rate() * 3.0) as u64;
                requests += completed;
                timeouts += (completed as f64 * failing) as u64;
            }
            clock.advance(interval);
            let reports = [report("a", requests, timeouts)];
            controller.update(&windows.advance(&reports, interval));
        }
        controller.current_rate()
    };
    run(60, true, 0.0);
    let after_burst = run(9, true, 0.5);
    assert!(after_burst < 500.0, "no reaction: {after_burst:.0}");
    let recovered = run(300, true, 0.0);
    assert!(recovered > 900.0, "stayed at {recovered:.0}");
    // Nothing completes any more, while requests are in flight.
    let stalled = run(90, false, 0.0);
    assert!(stalled < 300.0, "stall not seen: {stalled:.0}");
}
