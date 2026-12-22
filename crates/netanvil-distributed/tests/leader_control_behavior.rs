//! What the leader tells its rate controller. Uses mock nodes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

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
        .block_on(leader.run());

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
